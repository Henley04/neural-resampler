//! 控制台 / 日志输出编码适配。
//!
//! ## 为什么需要这一层
//!
//! 进程的 stdout / stderr 只是**字节流**，最终显示成什么字符取决于读取方怎么解码。
//! OpenUtau 通过 `Process.StartInfo` 重定向本程序输出时没有设置
//! `StandardOutputEncoding` / `StandardErrorEncoding`，.NET 于是回退到「控制台
//! 输出代码页」——中文 Windows 上是 CP936（GBK）。而 Rust 的 `println!`、
//! `eprintln!` 与 `env_logger` 一律写 UTF-8，于是编辑器日志面板里的中文全部变成
//! 「妯″瀷鐩綍」这类乱码（UTF-8 字节被按 GBK 逐字节解释）。
//!
//! 这里在写字节流之前把 UTF-8 文本转成宿主期望的代码页：
//!
//! | 场景 | 目标代码页 |
//! | --- | --- |
//! | 输出被重定向（管道 / 文件） | 系统 ANSI 代码页 `GetACP()`，中文系统为 936 |
//! | 输出是控制台 | 控制台输出代码页 `GetConsoleOutputCP()`，跟随 `chcp` |
//! | 非 Windows | UTF-8 原样输出 |
//!
//! 需要强制指定时用环境变量 [`ENCODING_ENV`]：
//!
//! ```text
//! NR_LOG_ENCODING=utf-8     # 强制 UTF-8（现代终端、CI、WSL）
//! NR_LOG_ENCODING=ansi      # 系统 ANSI 代码页
//! NR_LOG_ENCODING=oem       # 系统 OEM 代码页（cmd 默认）
//! NR_LOG_ENCODING=gbk       # 明确指定
//! NR_LOG_ENCODING=932       # 直接给代码页数字
//! ```
//!
//! 目标代码页无法表示的字符（例如 GBK 里的 emoji）退化为 `?`，不会输出
//! `&#128512;` 这类数字实体，也不会导致写入失败。

use std::io::{self, IsTerminal, Write};

use encoding_rs::{EncoderResult, Encoding};

/// 覆盖输出编码的环境变量名。
pub const ENCODING_ENV: &str = "NR_LOG_ENCODING";

/// 目标编码；`None` 表示无需转码，UTF-8 原样写出。
type TargetEncoding = Option<&'static Encoding>;

/// 按宿主代码页转码的控制台 / 日志 writer。
///
/// 非 Windows 平台、或目标代码页就是 UTF-8 时，行为等价于直接写原始字节流。
pub struct ConsoleWriter {
    sink: Box<dyn Write + Send>,
    encoding: TargetEncoding,
    /// 跨 `write` 调用被切断的 UTF-8 尾巴，等下一次调用补齐。
    pending: Vec<u8>,
}

impl ConsoleWriter {
    /// 以指定编码包装任意字节流。
    pub fn with_encoding(sink: Box<dyn Write + Send>, encoding: TargetEncoding) -> Self {
        Self {
            sink,
            encoding,
            pending: Vec::new(),
        }
    }

    /// 包装 stdout。
    pub fn stdout() -> Self {
        let out = io::stdout();
        let encoding = detect_encoding(out.is_terminal());
        Self::with_encoding(Box::new(out), encoding)
    }

    /// 包装 stderr。
    pub fn stderr() -> Self {
        let err = io::stderr();
        let encoding = detect_encoding(err.is_terminal());
        Self::with_encoding(Box::new(err), encoding)
    }

    /// 当前 writer 使用的目标编码（`None` = UTF-8）。
    pub fn encoding(&self) -> TargetEncoding {
        self.encoding
    }

    /// 把一段 UTF-8 字节转码后写入。返回写入的**源**字节数（`write` 的契约）。
    fn write_transcoded(&mut self, buf: &[u8]) -> io::Result<()> {
        let enc = match self.encoding {
            Some(enc) => enc,
            None => return self.sink.write_all(buf),
        };

        // 拼接上次残留的不完整序列。日志是逐行写入的，残留通常为空；
        // 但 `io::Write` 允许调用方在任意位置切断，这里必须能拼回去。
        let data = if self.pending.is_empty() {
            buf.to_vec()
        } else {
            let mut data = std::mem::take(&mut self.pending);
            data.extend_from_slice(buf);
            data
        };

        let mut rest = data.as_slice();
        loop {
            match std::str::from_utf8(rest) {
                Ok(text) => {
                    self.write_str(enc, text)?;
                    return Ok(());
                }
                Err(err) => {
                    let valid = err.valid_up_to();
                    if valid > 0 {
                        // SAFETY: `valid_up_to` 之前的部分已由 `from_utf8` 校验为合法 UTF-8。
                        let text = unsafe { std::str::from_utf8_unchecked(&rest[..valid]) };
                        self.write_str(enc, text)?;
                    }
                    match err.error_len() {
                        // 尾部是被切断的多字节序列：留到下次写入时再拼。
                        None => {
                            self.pending.extend_from_slice(&rest[valid..]);
                            return Ok(());
                        }
                        // 真·非法字节：用 U+FFFD 顶替，继续处理后面的内容。
                        Some(bad) => {
                            self.write_str(enc, "\u{FFFD}")?;
                            rest = &rest[valid + bad..];
                            if rest.is_empty() {
                                return Ok(());
                            }
                        }
                    }
                }
            }
        }
    }

    /// 把 `text` 按 `enc` 编码后追加到 sink。
    fn write_str(&mut self, enc: &'static Encoding, text: &str) -> io::Result<()> {
        let mut out = Vec::with_capacity(text.len() + 8);
        let mut encoder = enc.new_encoder();
        let mut rest = text;
        loop {
            // 必须用 `_to_vec_` 变体：不带该后缀的版本接收 `&mut [u8]` 切片，
            // 传 `&mut Vec` 会被强转成空切片，永远返回 OutputFull。
            let (result, read) =
                encoder.encode_from_utf8_to_vec_without_replacement(rest, &mut out, true);
            rest = &rest[read..];
            match result {
                EncoderResult::InputEmpty => break,
                EncoderResult::OutputFull => {
                    // `_to_vec_` 变体只写空闲容量、不自动扩容，预留后重试。
                    out.reserve(rest.len() + 8);
                    continue;
                }
                EncoderResult::Unmappable(ch) => {
                    // 该字符在目标代码页里不存在（例如 GBK 下的 emoji）。
                    out.push(b'?');
                    if rest.is_empty() {
                        break;
                    }
                    // encoding_rs 的 `read` 已经跨过该字符；这里再做一次兜底判断，
                    // 避免某些实现下 `read` 不含该字符时原地打转。
                    if rest.starts_with(ch) {
                        rest = &rest[ch.len_utf8()..];
                    }
                    if rest.is_empty() {
                        break;
                    }
                }
            }
        }
        self.sink.write_all(&out)
    }
}

impl Write for ConsoleWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_transcoded(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.pending.is_empty() {
            // 残留的半截字符（上游没写完就 flush）：按替换字符收尾，避免丢日志。
            let leftover = std::mem::take(&mut self.pending);
            let text = String::from_utf8_lossy(&leftover).into_owned();
            match self.encoding {
                Some(enc) => self.write_str(enc, &text)?,
                None => self.sink.write_all(&leftover)?,
            }
        }
        self.sink.flush()
    }
}

/// 解析本进程该用的目标编码。
///
/// `is_terminal` 指对应流是否直接连到控制台（决定读 `GetConsoleOutputCP` 还是 `GetACP`）。
pub fn detect_encoding(is_terminal: bool) -> TargetEncoding {
    if let Some(forced) = encoding_override() {
        return forced;
    }
    if !cfg!(windows) {
        // Unix 终端 / 管道约定都是 UTF-8。
        return None;
    }
    encoding_for_codepage(platform::output_codepage(is_terminal))
}

/// 读取 [`ENCODING_ENV`]。外层 `Some` 表示用户显式指定，内层 `None` 表示 UTF-8。
fn encoding_override() -> Option<TargetEncoding> {
    let raw = std::env::var(ENCODING_ENV).ok()?;
    let value = raw.trim().to_ascii_lowercase();
    if value.is_empty() {
        return None;
    }
    let enc = match value.as_str() {
        "utf8" | "utf-8" | "utf_8" | "65001" => None,
        "ansi" | "acp" | "system" | "default" => {
            encoding_for_codepage(platform::ansi_codepage()).or(Some(encoding_rs::GBK))
        }
        "oem" => encoding_for_codepage(platform::oem_codepage()).or(Some(encoding_rs::GBK)),
        "gbk" | "gb18030" | "cp936" | "936" => Some(encoding_rs::GBK),
        "sjis" | "shift-jis" | "shift_jis" | "cp932" | "932" => Some(encoding_rs::SHIFT_JIS),
        "big5" | "cp950" | "950" => Some(encoding_rs::BIG5),
        "euc-kr" | "euckr" | "cp949" | "949" => Some(encoding_rs::EUC_KR),
        other => match other.parse::<u32>() {
            Ok(cp) => encoding_for_codepage(cp),
            // 无法识别的取值当作没设置，避免因为一个笔误把输出变成乱码。
            Err(_) => return None,
        },
    };
    Some(enc)
}

/// Windows 代码页 → `encoding_rs` 编码表。`None` 表示 UTF-8 或无对应表。
///
/// `encoding_rs` 只实现 WHATWG Encoding 标准里的编码，因此这里只覆盖常见代码页；
/// 其余代码页回退为 UTF-8 原样输出（可用 [`ENCODING_ENV`] 显式指定）。
pub fn encoding_for_codepage(codepage: u32) -> TargetEncoding {
    use encoding_rs::*;
    match codepage {
        65001 => None,
        936 | 54936 => Some(GBK),
        950 => Some(BIG5),
        932 => Some(SHIFT_JIS),
        949 => Some(EUC_KR),
        866 => Some(IBM866),
        874 => Some(WINDOWS_874),
        1250 => Some(WINDOWS_1250),
        1251 => Some(WINDOWS_1251),
        1252 => Some(WINDOWS_1252),
        1253 => Some(WINDOWS_1253),
        1254 => Some(WINDOWS_1254),
        1255 => Some(WINDOWS_1255),
        1256 => Some(WINDOWS_1256),
        1257 => Some(WINDOWS_1257),
        1258 => Some(WINDOWS_1258),
        10000 => Some(MACINTOSH),
        20866 => Some(KOI8_R),
        21866 => Some(KOI8_U),
        28592 => Some(ISO_8859_2),
        28593 => Some(ISO_8859_3),
        28594 => Some(ISO_8859_4),
        28595 => Some(ISO_8859_5),
        28596 => Some(ISO_8859_6),
        28597 => Some(ISO_8859_7),
        28598 => Some(ISO_8859_8),
        // encoding_rs 没有 ISO-8859-9（Windows 上同义的 28599 即 CP1254）
        28599 => Some(WINDOWS_1254),
        28603 => Some(ISO_8859_13),
        28605 => Some(ISO_8859_15),
        51932 => Some(EUC_JP),
        50220..=50222 => Some(ISO_2022_JP),
        _ => None,
    }
}

/// Win32 代码页查询。非 Windows 一律返回 65001。
#[cfg(windows)]
mod platform {
    extern "system" {
        fn GetACP() -> u32;
        fn GetOEMCP() -> u32;
        fn GetConsoleOutputCP() -> u32;
    }

    /// 系统 ANSI 代码页（.NET `Encoding.Default` 在管道场景下的取值来源）。
    pub fn ansi_codepage() -> u32 {
        let cp = unsafe { GetACP() };
        if cp == 0 {
            65001
        } else {
            cp
        }
    }

    /// 系统 OEM 代码页（传统 cmd 控制台默认代码页）。
    pub fn oem_codepage() -> u32 {
        let cp = unsafe { GetOEMCP() };
        if cp == 0 {
            65001
        } else {
            cp
        }
    }

    /// 决定输出字节该怎么编码的代码页。
    ///
    /// 连到控制台时跟随 `chcp`（`GetConsoleOutputCP`）；被重定向时没有任何 API
    /// 能问出父进程的期望，只能按系统 ANSI 代码页走——这正是 .NET 在无控制台
    /// 句柄时 `Console.OutputEncoding` 的回退路径。
    pub fn output_codepage(is_terminal: bool) -> u32 {
        if is_terminal {
            let cp = unsafe { GetConsoleOutputCP() };
            if cp != 0 {
                return cp;
            }
        }
        ansi_codepage()
    }
}

#[cfg(not(windows))]
mod platform {
    pub fn ansi_codepage() -> u32 {
        65001
    }

    pub fn oem_codepage() -> u32 {
        65001
    }

    pub fn output_codepage(_is_terminal: bool) -> u32 {
        65001
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// 可共享读取的测试用 sink。
    #[derive(Clone, Default)]
    struct SharedSink(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn writer(enc: TargetEncoding) -> (ConsoleWriter, SharedSink) {
        let sink = SharedSink::default();
        let w = ConsoleWriter::with_encoding(Box::new(sink.clone()), enc);
        (w, sink)
    }

    #[test]
    fn gbk_codepage_is_mapped() {
        assert_eq!(encoding_for_codepage(936), Some(encoding_rs::GBK));
        assert_eq!(encoding_for_codepage(65001), None);
    }

    /// 回归测试：中文日志在 GBK 宿主下必须输出 GBK 字节，而不是 UTF-8。
    #[test]
    fn chinese_log_is_transcoded_to_gbk() {
        let (mut w, sink) = writer(Some(encoding_rs::GBK));
        write!(w, "模型目录：NR_MODELS_DIR 指定").unwrap();
        w.flush().unwrap();

        let got = sink.0.lock().unwrap().clone();
        let expected = encoding_rs::GBK.encode("模型目录：NR_MODELS_DIR 指定").0;
        assert_eq!(got, expected.to_vec());

        // 反向验证：按 GBK 解码回来应是原文（这正是 OpenUtau 的解码路径）。
        let (decoded, _, had_errors) = encoding_rs::GBK.decode(&got);
        assert!(!had_errors);
        assert_eq!(decoded, "模型目录：NR_MODELS_DIR 指定");
    }

    #[test]
    fn utf8_passthrough_when_no_encoding() {
        let (mut w, sink) = writer(None);
        write!(w, "中文原样").unwrap();
        w.flush().unwrap();
        assert_eq!(sink.0.lock().unwrap().clone(), "中文原样".as_bytes());
    }

    /// `Write` 允许在任意字节边界切断调用，多字节字符不能因此损坏。
    #[test]
    fn split_multibyte_sequence_is_reassembled() {
        let (mut w, sink) = writer(Some(encoding_rs::GBK));
        let text = "渲染完成";
        let bytes = text.as_bytes();
        for chunk in bytes.chunks(2) {
            w.write_all(chunk).unwrap();
        }
        w.flush().unwrap();
        let got = sink.0.lock().unwrap().clone();
        assert_eq!(got, encoding_rs::GBK.encode(text).0.to_vec());
    }

    /// 目标代码页装不下的字符退化为 `?`，而不是数字实体或写入失败。
    #[test]
    fn unmappable_char_becomes_question_mark() {
        let (mut w, sink) = writer(Some(encoding_rs::GBK));
        write!(w, "完成🎉").unwrap();
        w.flush().unwrap();
        let got = sink.0.lock().unwrap().clone();
        assert_eq!(got, encoding_rs::GBK.encode("完成?").0.to_vec());
    }

    /// 非法字节不应让写日志这一步失败。
    #[test]
    fn invalid_utf8_is_replaced() {
        let (mut w, sink) = writer(Some(encoding_rs::GBK));
        w.write_all(b"ok\xff!").unwrap();
        w.flush().unwrap();
        // U+FFFD 本身在 GBK 里也没有，会被再降级一次成 `?`。
        assert_eq!(sink.0.lock().unwrap().clone(), b"ok?!".to_vec());
    }

    #[test]
    fn env_override_is_parsed() {
        // 该用例独占环境变量，避免与其它测试并发冲突。
        let prev = std::env::var(ENCODING_ENV).ok();
        std::env::set_var(ENCODING_ENV, "utf-8");
        assert_eq!(encoding_override(), Some(None));
        std::env::set_var(ENCODING_ENV, "gbk");
        assert_eq!(encoding_override(), Some(Some(encoding_rs::GBK)));
        std::env::set_var(ENCODING_ENV, "936");
        assert_eq!(encoding_override(), Some(Some(encoding_rs::GBK)));
        std::env::set_var(ENCODING_ENV, "no-such-encoding");
        assert_eq!(encoding_override(), None);
        match prev {
            Some(v) => std::env::set_var(ENCODING_ENV, v),
            None => std::env::remove_var(ENCODING_ENV),
        }
    }
}
