//! neural-resampler CLI（`resampler` 可执行文件）
//!
//! * 直接以 UTAU 协议调用：`resampler in.wav out.wav C4 100 "" 0 500 0 0 100 0 !120 AA`
//! * 显式子命令：`render` / `batch` / `info` / `selftest` / `config`

use anyhow::{bail, Context as _, Result};
use clap::{Parser, Subcommand};
use neural_resampler::adapters::utau::{looks_like_utau_invocation, UtauAdapter};
use neural_resampler::adapters::Adapter;
use neural_resampler::config::ResamplerConfig;
use neural_resampler::core::pipeline::{engine_from_config, Engine};
use neural_resampler::core::protocol::UtauParams;
use std::path::{Path, PathBuf};

/// 按宿主代码页写一行到 stdout，替代 `println!`。
///
/// `println!` 直接写 UTF-8 字节，而 OpenUtau 之类的宿主按系统代码页（中文 Windows
/// 是 GBK）解码子进程输出，中文会变成「妯″瀷鐩綍」。这里统一走转码 writer，细节见
/// [`neural_resampler::logging`]。写入失败（宿主提前关闭管道等）静默忽略——日志写不
/// 出去不该影响渲染结果。
macro_rules! outln {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let mut writer = neural_resampler::logging::ConsoleWriter::stdout();
        let _ = writeln!(writer, $($arg)*);
    }};
}

/// 按宿主代码页写一段文本到 stderr。
fn err_write(text: &str) {
    use std::io::Write as _;
    let mut writer = neural_resampler::logging::ConsoleWriter::stderr();
    let _ = writer.write_all(text.as_bytes());
    let _ = writeln!(writer);
    let _ = writer.flush();
}

/// 解析命令行；失败时按宿主代码页输出 clap 的提示并退出。
///
/// clap 默认自己写标准流，中文帮助 / 错误会绕过编码适配层变乱码，所以这里接管输出。
fn parse_cli<I, T>(args: I) -> Cli
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(err) => {
            use std::io::Write as _;
            let code = err.exit_code();
            let mut writer = if err.use_stderr() {
                neural_resampler::logging::ConsoleWriter::stderr()
            } else {
                neural_resampler::logging::ConsoleWriter::stdout()
            };
            let _ = write!(writer, "{err}");
            let _ = writer.flush();
            std::process::exit(code);
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "resampler",
    version,
    // UTAU 的 cutoff / offset 等参数可能为负数，必须允许 `-50` 这类取值
    allow_negative_numbers = true,
    about = "通用神经重采样器引擎（Rust + ONNX / FCPE + PC-NSF-HiFiGAN）",
    long_about = "UTAU / OpenUtau resampler 的纯 Rust 实现：保留 oto.ini 与声库 WAV，\
                  替换重采样引擎为神经声码器方案。直接传入 UTAU 的 13 个参数即可作为 resampler 使用。"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// 配置文件路径
    #[arg(long, global = true, value_name = "FILE")]
    config: Option<PathBuf>,

    /// 模型根目录（覆盖配置中的 models_dir）
    #[arg(long, global = true, value_name = "DIR")]
    models: Option<PathBuf>,

    /// 日志级别（error/warn/info/debug/trace）
    #[arg(long, global = true, default_value = "info")]
    log_level: String,

    /// 日志格式：text 或 json
    #[arg(long, global = true, default_value = "text")]
    log_format: String,

    /// 允许模型缺失时以降级后端（stub）继续渲染（仅限离线自测）
    #[arg(long, global = true)]
    allow_stub: bool,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// 按 UTAU 协议渲染单个音符
    #[command(allow_negative_numbers = true)]
    Render(RenderArgs),
    /// 批量渲染：每行一组 UTAU 参数
    Batch {
        /// 参数清单文件
        #[arg(value_name = "LIST_FILE")]
        list: PathBuf,
        /// 并行线程数（0 = 自动）
        #[arg(long, default_value_t = 0)]
        jobs: usize,
    },
    /// 打印构建信息、配置与模型状态
    Info,
    /// 自检：生成测试音并跑通整条管线
    Selftest {
        /// 输出目录
        #[arg(long, default_value = "target/selftest")]
        out_dir: PathBuf,
    },
    /// 导出默认配置为 YAML
    Config {
        /// 输出路径
        #[arg(value_name = "FILE")]
        output: PathBuf,
    },
}

#[derive(Debug, clap::Args)]
struct RenderArgs {
    /// 输入 WAV
    #[arg(value_name = "IN")]
    input: PathBuf,
    /// 输出 WAV
    #[arg(value_name = "OUT")]
    output: PathBuf,
    /// 音名（如 C4）
    #[arg(default_value = "C4")]
    pitch: String,
    /// 力度
    #[arg(default_value_t = 100.0)]
    velocity: f32,
    /// flags
    #[arg(default_value = "")]
    flags: String,
    /// 左空白（毫秒）
    #[arg(default_value_t = 0.0)]
    offset: f64,
    /// 要求长度（毫秒）
    #[arg(default_value_t = 1000.0)]
    length: f64,
    /// 子音部（毫秒）
    #[arg(default_value_t = 0.0)]
    consonant: f64,
    /// 右侧空白（毫秒）
    #[arg(default_value_t = 0.0)]
    cutoff: f64,
    /// 音量（%）
    #[arg(default_value_t = 100.0)]
    volume: f64,
    /// 调制（%）
    #[arg(default_value_t = 0.0)]
    modulation: f64,
    /// 速度（!BPM 或 BPM）
    #[arg(default_value = "!120")]
    tempo: String,
    /// pitchBend 字符串
    #[arg(default_value = "AA")]
    pitch_string: String,
}

/// 全局选项名（可出现在裸 UTAU 调用之前）。
const GLOBAL_FLAGS: [&str; 4] = ["--config", "--models", "--log-level", "--log-format"];

/// 无值的全局开关（布尔 flag，不吞下一个参数）。
const GLOBAL_FLAGLESS: [&str; 1] = ["--allow-stub"];

/// 把开头的全局选项与后续参数分开。
///
/// 这样 `resampler --models /path in.wav out.wav C4 ...` 也能走 UTAU 协议路径，
/// 便于在不改动宿主调用方式的前提下指定模型目录。
fn split_global_flags(raw: &[String]) -> (Vec<String>, Vec<String>) {
    let mut globals = Vec::new();
    let mut i = 0;
    while i < raw.len() {
        let a = raw[i].as_str();
        let name = a.split('=').next().unwrap_or(a);
        if GLOBAL_FLAGLESS.contains(&name) {
            globals.push(a.to_string());
            i += 1;
        } else if GLOBAL_FLAGS.contains(&name) {
            globals.push(a.to_string());
            if !a.contains('=') {
                if let Some(v) = raw.get(i + 1) {
                    globals.push(v.clone());
                    i += 1;
                }
            }
            i += 1;
        } else {
            break;
        }
    }
    (globals, raw[i..].to_vec())
}

/// 从分离出的全局选项里取出常用项（配置路径、模型目录、日志）。
fn globals_to_cli(globals: &[String]) -> Cli {
    let mut args = vec!["resampler".to_string()];
    args.extend_from_slice(globals);
    args.push("info".to_string()); // 占位子命令，保证能解析
    parse_cli(args)
}

fn main() {
    if let Err(err) = run() {
        // 错误也走转码 writer：模型缺失这类提示是写给用户看的，
        // 默认的 `Error: ...` 由 std 直接写 UTF-8，会在宿主日志里变成乱码。
        err_write(&format!("Error: {err:?}"));
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let (globals, rest) = split_global_flags(&raw);

    // UTAU / OpenUtau 调用：13 个位置参数（最少 4 个）
    if looks_like_utau_invocation(&rest) {
        let cli = globals_to_cli(&globals);
        init_logger(&cli.log_level, &cli.log_format);
        let adapter = UtauAdapter::new();
        let params = adapter.parse(&rest)?;
        let engine = engine_from_config(cli.config.as_deref(), cli.models.as_deref())?;
        ensure_real_vocoder(&engine, &cli)?;
        let stats = adapter.render(&engine, &params)?;
        log::info!(
            "渲染完成: {:?} → {:?}（{} 帧 / {:.1}ms / {:.1}ms）",
            params.input_file,
            params.output_file,
            stats.frames,
            stats.duration_ms,
            stats.elapsed_ms
        );
        return Ok(());
    }

    let cli = parse_cli(std::env::args());
    init_logger(&cli.log_level, &cli.log_format);

    match cli.command.as_ref() {
        Some(Commands::Render(a)) => cmd_render(&cli, a),
        Some(Commands::Batch { list, jobs }) => cmd_batch(&cli, list, *jobs),
        Some(Commands::Info) => cmd_info(&cli),
        Some(Commands::Selftest { out_dir }) => cmd_selftest(&cli, out_dir),
        Some(Commands::Config { output }) => cmd_config(&cli, output),
        None => {
            // 没有子命令且不是 UTAU 调用 → 打印帮助（parse_cli 内部会 exit(0)）
            parse_cli(["resampler", "--help"]);
            Ok(())
        }
    }
}

fn init_logger(level: &str, format: &str) {
    use std::str::FromStr;
    let level = log::LevelFilter::from_str(level).unwrap_or(log::LevelFilter::Info);
    let mut builder = env_logger::Builder::new();
    builder.filter_level(level);
    // 输出统一走按宿主代码页转码的 writer，否则 OpenUtau 日志面板里中文全是乱码。
    builder.target(env_logger::Target::Pipe(Box::new(
        neural_resampler::logging::ConsoleWriter::stderr(),
    )));
    if format.eq_ignore_ascii_case("json") {
        builder.format(|buf, record| {
            use std::io::Write;
            writeln!(
                buf,
                "{{\"level\":\"{}\",\"target\":\"{}\",\"message\":\"{}\"}}",
                record.level(),
                record.target(),
                record.args()
            )
        });
    } else {
        builder.format_timestamp_millis();
    }
    let _ = builder.try_init();
}

fn build_engine(cli: &Cli) -> Result<Engine> {
    engine_from_config(cli.config.as_deref(), cli.models.as_deref())
}

/// 是否豁免 stub 降级限制（`--allow-stub` 或 `NR_ALLOW_STUB=1/true`）。
fn stub_allowed(cli: &Cli) -> bool {
    if cli.allow_stub {
        return true;
    }
    matches!(
        std::env::var("NR_ALLOW_STUB").map(|v| v.to_ascii_lowercase()),
        Ok(ref v) if v == "1" || v == "true"
    )
}

/// 渲染前守卫：声码器处于 stub 降级后端时拒绝渲染。
///
/// 背景：OpenUtau 会把 resampler 可执行文件单独复制进 `Resamplers/`，
/// 子进程工作目录下没有模型，引擎会静默降级为占位后端且 exit 0，
/// 用户只得到音质不可用的音频而毫无感知。此处改为：
///
/// 1. 向可执行文件同级目录写三语警告文件（幂等，尽力而为）
/// 2. stderr 打印三语修复指引（会进入 OpenUtau 的错误弹窗与日志）
/// 3. 返回错误 → 进程退出码非 0，且**不写输出文件** →
///    OpenUtau 因输出文件缺失抛 `ResamplerFailedException` 弹错
///
/// 例外：`--allow-stub` / `NR_ALLOW_STUB=1`（离线自测用），selftest 子命令天然豁免。
fn ensure_real_vocoder(engine: &Engine, cli: &Cli) -> Result<()> {
    if !engine.is_stub() || stub_allowed(cli) {
        return Ok(());
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            neural_resampler::core::pipeline::write_missing_model_warning(dir);
        }
    }
    let msg = neural_resampler::core::pipeline::stub_degraded_message();
    err_write(&msg);
    bail!("声码器模型缺失（stub 降级被拒绝渲染）；详见上方说明 / see message above")
}

fn cmd_render(cli: &Cli, a: &RenderArgs) -> Result<()> {
    let params = UtauParams {
        input_file: a.input.clone(),
        output_file: a.output.clone(),
        pitch: a.pitch.clone(),
        pitch_midi: neural_resampler::core::protocol::note_to_midi(&a.pitch).ok(),
        velocity: a.velocity,
        flags: a.flags.clone(),
        flag_map: neural_resampler::core::protocol::parse_flags(&a.flags),
        offset: a.offset,
        length_req: a.length,
        consonant: a.consonant,
        cutoff: a.cutoff,
        volume: a.volume,
        modulation: a.modulation,
        tempo: neural_resampler::core::protocol::parse_tempo(&a.tempo),
        pitch_bends: neural_resampler::core::protocol::decode_pitch_bends(&a.pitch_string)?,
    };
    if params.pitch_midi.is_none() {
        bail!("无法解析音名: {}", a.pitch);
    }
    let engine = build_engine(cli)?;
    ensure_real_vocoder(&engine, cli)?;
    let stats = engine.run_pipeline(&params)?;
    outln!(
        "已写出 {:?}：{} 帧 / {:.1}ms / 后端 {} / F0 {} / 耗时 {:.1}ms",
        a.output,
        stats.frames,
        stats.duration_ms,
        stats.backend,
        stats.f0_backend,
        stats.elapsed_ms
    );
    Ok(())
}

fn cmd_batch(cli: &Cli, list: &Path, jobs: usize) -> Result<()> {
    let text = std::fs::read_to_string(list).with_context(|| format!("读取清单失败: {list:?}"))?;
    let lines: Vec<Vec<String>> = text
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| l.split_whitespace().map(|s| s.to_string()).collect())
        .collect();
    if lines.is_empty() {
        bail!("清单为空: {list:?}");
    }

    // 整个批量过程共享一个引擎：Engine 的推理会话由 Mutex 保护且整体
    // Send+Sync，可安全地跨线程复用。之前每行都重建引擎，97MB 的 ONNX
    // 模型被反复加载（每行多 ~80ms），多会话内部线程互相争抢还会让
    // --jobs 的并行收益变成负数。
    let engine = std::sync::Arc::new(build_engine(cli)?);
    ensure_real_vocoder(&engine, cli)?;

    if jobs > 1 {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(jobs).build()?;
        pool.install(|| {
            lines
                .par_iter()
                .map(|args| render_one(&engine, args))
                .collect::<Result<Vec<_>>>()
        })?;
    } else {
        for args in &lines {
            render_one(&engine, args)?;
        }
    }
    outln!("批量渲染完成：{} 条", lines.len());
    Ok(())
}

fn render_one(engine: &Engine, args: &[String]) -> Result<()> {
    let adapter = UtauAdapter::new();
    let params = adapter.parse(args)?;
    let stats = adapter.render(engine, &params)?;
    outln!(
        "{:?} → {:?}（{} 帧 / {:.1}ms）",
        params.input_file,
        params.output_file,
        stats.frames,
        stats.duration_ms
    );
    Ok(())
}

use rayon::prelude::*;

fn cmd_info(cli: &Cli) -> Result<()> {
    let cfg = match cli.config.as_deref() {
        Some(p) => ResamplerConfig::load(p)?,
        None => ResamplerConfig::default_yaml()?,
    };
    let mut cfg = cfg;
    if let Some(dir) = neural_resampler::core::pipeline::resolve_models_dir(cli.models.as_deref()) {
        cfg.models_dir = dir;
    }
    let vocoder = cfg.model_path(&cfg.vocoder.model);
    let fcpe = cfg.model_path(&cfg.f0.model);

    outln!("neural-resampler {}", neural_resampler::VERSION);
    outln!("构建信息: {}", neural_resampler::BUILD_INFO);
    outln!("配置指纹: {}", cfg.digest());
    outln!("--- 模型 ---");
    outln!("声码器  : {vocoder:?}  [{}]", exists_mark(&vocoder));
    outln!("FCPE    : {fcpe:?}  [{}]", exists_mark(&fcpe));
    if let Some(hn) = &cfg.vocoder.hnsep_model {
        let p = cfg.model_path(hn);
        outln!("HN-SEP  : {p:?}  [{}]", exists_mark(&p));
    }
    outln!("--- 频谱 / F0 ---");
    outln!(
        "采样率  : {} Hz，Mel {} bin，帧移 {}/{}",
        cfg.mel.sample_rate,
        cfg.mel.n_mels,
        cfg.mel.origin_hop_size,
        cfg.mel.hop_size
    );
    outln!("F0 后端 : {:?} / 模式 {:?}", cfg.f0.backend, cfg.f0.mode);
    let engine = build_engine(cli)?;
    outln!("--- 运行时 ---");
    outln!("声码器后端: {}", engine.backend_name());
    outln!("F0 后端    : {}", engine.f0_backend_name());
    Ok(())
}

fn exists_mark(p: &Path) -> &'static str {
    if p.exists() {
        "已就绪"
    } else {
        "缺失"
    }
}

fn cmd_selftest(cli: &Cli, out_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(out_dir)?;
    let input = out_dir.join("selftest_input.wav");
    let output = out_dir.join("selftest_output.wav");

    // 生成一段 440Hz 测试音（1 秒）
    let sr = 44100u32;
    let samples: Vec<f32> = (0..sr as usize)
        .map(|i| {
            let t = i as f32 / sr as f32;
            (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.4
                + 0.05 * (2.0 * std::f32::consts::PI * 880.0 * t).sin()
        })
        .collect();
    neural_resampler::core::audio::write_wav(&input, &samples, sr, 16)?;
    outln!("已生成测试输入: {input:?}");

    let params = UtauParams {
        input_file: input.clone(),
        output_file: output.clone(),
        pitch: "A4".into(),
        pitch_midi: Some(69.0),
        velocity: 100.0,
        flags: String::new(),
        flag_map: Default::default(),
        offset: 50.0,
        length_req: 500.0,
        consonant: 60.0,
        cutoff: -50.0,
        volume: 100.0,
        modulation: 0.0,
        tempo: 120.0,
        pitch_bends: vec![0.0; 64],
    };
    let engine = build_engine(cli)?;
    let stats = engine.run_pipeline(&params)?;
    outln!("渲染完成: {stats:?}");
    let written = neural_resampler::core::audio::read_wav(&output)?;
    outln!(
        "输出: {output:?}（{} 样本 / {:.1}ms / 峰值 {:.3}）",
        written.len(),
        written.duration_ms(),
        written.peak()
    );
    if written.is_empty() {
        bail!("自检失败：输出为空");
    }
    outln!("自检通过");
    Ok(())
}

fn cmd_config(cli: &Cli, output: &Path) -> Result<()> {
    let cfg = match cli.config.as_deref() {
        Some(p) => ResamplerConfig::load(p)?,
        None => ResamplerConfig::default_yaml()?,
    };
    cfg.save(output)?;
    outln!("已导出配置: {output:?}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stub_allowed_by_flag_or_env() {
        let cli = globals_to_cli(&["--allow-stub".to_string()]);
        assert!(stub_allowed(&cli));
        let cli = globals_to_cli(&[]);
        assert!(!stub_allowed(&cli));

        std::env::set_var("NR_ALLOW_STUB", "1");
        assert!(stub_allowed(&cli));
        std::env::set_var("NR_ALLOW_STUB", "true");
        assert!(stub_allowed(&cli));
        std::env::set_var("NR_ALLOW_STUB", "0");
        assert!(!stub_allowed(&cli));
        std::env::set_var("NR_ALLOW_STUB", "false");
        assert!(!stub_allowed(&cli));
        std::env::remove_var("NR_ALLOW_STUB");
        assert!(!stub_allowed(&cli));
    }

    #[test]
    fn utau_invocation_with_allow_stub_flag_splits_globals() {
        let raw = vec![
            "--allow-stub".to_string(),
            "in.wav".to_string(),
            "out.wav".to_string(),
            "C4".to_string(),
            "100".to_string(),
        ];
        let (globals, rest) = split_global_flags(&raw);
        assert_eq!(globals, vec!["--allow-stub".to_string()]);
        assert_eq!(rest.len(), 4);
    }
}
