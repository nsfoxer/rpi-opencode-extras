//! 命令输出的捕获、tail 截断与「按行识别 UTF-8 / 回退 GBK」解码。
//!
//! 语义：**保留最后 `maxBytes` 字节**（看错误尾巴最重要），被丢弃的前缀替换成
//! `[truncated N bytes]`。截断点会向回退到字符边界（UTF-8 或 GBK），避免把多字节字符切碎。
//!
//! 解码按行判断：整行是合法 UTF-8 → 原样保留；否则按 GBK（CP936）解码；
//! GBK 也解不出来（非法 / 不完整字节）→ UTF-8 lossy（U+FFFD）兜底，不 panic。
//! 按行而不是整段判断，是为了兼容 `echo 中文; ipconfig` 这类 UTF-8 与 GBK 混合输出：
//! Windows 原生程序（wevtutil / icacls / driverquery / sc 等）在中文系统上输出 GBK 字节。

/// 截断标记里用到的固定前后缀。
const TRUNCATED_PREFIX: &str = "[truncated ";

/// 截断对齐时允许跳过的最大字节数（UTF-8 单字符最多 4 字节，最多向前跳 3 字节）。
const MAX_UTF8_BOUNDARY_SKIP: usize = 3;

/// GBK 单字符最多 2 字节，截断点最多把 1 个尾字节留在保留区开头。
const MAX_GBK_BOUNDARY_SKIP: usize = 1;

/// 输出缓冲：只保留尾部，追加成本恒定。
///
/// 追加时若超出上限，从**前端**丢弃最旧的数据（丢弃量累计到 `dropped`），
/// 因此内存占用永远不超过 `max_bytes + max_chunk`。
#[derive(Debug)]
pub struct TailBuffer {
    /// 已保留的字节（尾部）。
    data: Vec<u8>,
    /// 已丢弃的字节数（用于 `[truncated N bytes]` 标记）。
    dropped: u64,
    /// 上限字节数。
    max_bytes: usize,
}

impl TailBuffer {
    /// 创建缓冲。
    ///
    /// 参数：`max_bytes` 保留上限，必须 > 0（配置层已校验）。
    pub fn new(max_bytes: usize) -> Self {
        let max_bytes = max_bytes.max(1);
        Self {
            data: Vec::new(),
            dropped: 0,
            max_bytes,
        }
    }

    /// 追加一段输出；超出上限时丢弃最旧字节。
    ///
    /// 参数：`chunk` 新到达的字节（stdout 与 stderr 合并后直接喂进来）。
    pub fn append(&mut self, chunk: &[u8]) {
        // 第一步：单块就超过上限时，只需要保留它的尾部，前面全部计入丢弃。
        if chunk.len() >= self.max_bytes {
            let keep_from = chunk.len() - self.max_bytes;
            self.dropped = self.dropped.saturating_add(self.data.len() as u64);
            self.dropped = self.dropped.saturating_add(keep_from as u64);
            self.data.clear();
            self.data.extend_from_slice(&chunk[keep_from..]);
            return;
        }

        // 第二步：常规路径，腾出空间后整块追加。
        let overflow = (self.data.len() + chunk.len()).saturating_sub(self.max_bytes);
        if overflow > 0 {
            self.data.drain(..overflow);
            self.dropped = self.dropped.saturating_add(overflow as u64);
        }
        self.data.extend_from_slice(chunk);
    }

    /// 已丢弃的字节数。
    #[allow(dead_code)]
    pub fn dropped_bytes(&self) -> u64 {
        self.dropped
    }

    /// 当前是否发生过截断。
    pub fn is_truncated(&self) -> bool {
        self.dropped > 0
    }

    /// 当前保留的原始字节（尾部）。
    #[allow(dead_code)]
    pub fn retained(&self) -> &[u8] {
        &self.data
    }

    /// 渲染成给模型看的文本：必要时前置截断标记，并按行解码正文。
    ///
    /// 返回：`[truncated N bytes]` + 解码后的正文（未截断时没有标记）。
    /// 正文起点在截断时会回退到字符边界（UTF-8 或 GBK），避免开头出现半个字符。
    pub fn render(&self) -> String {
        let body = decode_from_char_boundary(&self.data, self.is_truncated());
        if !self.is_truncated() {
            return body;
        }
        // 第一步：拼标记。标记本身是 ASCII，与正文编码无关。
        let mut out = String::with_capacity(body.len() + 32);
        out.push_str(TRUNCATED_PREFIX);
        out.push_str(&self.dropped.to_string());
        out.push_str(" bytes]\n");
        out.push_str(&body);
        out
    }

    /// 渲染成没有截断标记的裸正文（用于 `list_cmds` 等只展示摘要的场景）。
    ///
    /// 与 [`TailBuffer::render`] 共用同一套对齐 + 按行解码逻辑，只是不拼标记。
    #[allow(dead_code)]
    pub fn render_body(&self) -> String {
        decode_from_char_boundary(&self.data, self.is_truncated())
    }
}

/// 解码保留区字节：先对齐截断点（若发生过截断），再按行识别 UTF-8 / GBK。
///
/// 参数：`data` 原始字节；`truncated` 为 `true` 表示 `data` 是被截断后的尾部，
/// 起点可能是半个字符，需要先对齐。
/// 返回：解码后的文本；任何情况下都不 panic。
fn decode_from_char_boundary(data: &[u8], truncated: bool) -> String {
    // 第一步：整段就是合法 UTF-8（含纯 ASCII 快路径）时直接返回，不做逐行扫描。
    if let Ok(text) = std::str::from_utf8(data) {
        return text.to_string();
    }

    // 第二步：发生过截断时，先丢掉起点处被切碎的半个字符。
    let aligned = if truncated { align_start(data) } else { data };

    // 第三步：逐行判断编码并拼接结果。
    decode_mixed(aligned)
}

/// 对齐截断后的保留区起点：找一个跳过量，让首行重新从完整字符开始。
///
/// 说明：截断只会影响起点，所以只看第一行（到第一个 `\n` 为止）。
/// 顺序：首行本身合法 UTF-8 → 不动；否则先试 UTF-8 字符边界（合法 UTF-8 行优先），
/// 再试 GBK 字符边界；都对不上时保持原样交给解码兜底。
/// 返回：对齐后的切片（可能是原切片的子切片，也可能是空切片）。
fn align_start(data: &[u8]) -> &[u8] {
    // 第一步：截出首行（不含换行符）。
    let first_line = match data.iter().position(|&byte| byte == b'\n') {
        Some(end) => &data[..end],
        None => data,
    };

    // 第二步：首行本身合法 UTF-8 说明截断点正好在边界，不需要跳过任何字节。
    if std::str::from_utf8(first_line).is_ok() {
        return data;
    }

    // 第三步：按 UTF-8 字符边界对齐（最多向前跳 3 字节，且至少保留 1 个字节）。
    let utf8_limit = MAX_UTF8_BOUNDARY_SKIP.min(first_line.len().saturating_sub(1));
    for skip in 1..=utf8_limit {
        if std::str::from_utf8(&first_line[skip..]).is_ok() {
            return &data[skip..];
        }
    }

    // 第四步：首行本身能按 GBK 完整解码，说明截断点正好在 GBK 字符边界。
    if gbk_decode_exact(first_line).is_some() {
        return data;
    }

    // 第五步：按 GBK 字符边界对齐（最多丢 1 个被切断的尾字节；允许整行丢空）。
    let gbk_limit = MAX_GBK_BOUNDARY_SKIP.min(first_line.len());
    for skip in 1..=gbk_limit {
        if gbk_decode_exact(&first_line[skip..]).is_some() {
            return &data[skip..];
        }
    }

    // 第六步：对不上边界（数据本身是非法字节），保持原样由 lossy 兜底。
    data
}

/// 按行解码整段字节。
///
/// 规则：每个 `\n` 分隔的行单独判断编码，换行符本身按 ASCII 原样补回；
/// 最后一段没有换行符时也会解码。
/// 参数：`data` 原始字节。
/// 返回：解码后的文本。
fn decode_mixed(data: &[u8]) -> String {
    // 第一步：预分配一份与原始字节等长的容量（GBK → UTF-8 通常不会膨胀太多）。
    let mut out = String::with_capacity(data.len());
    let mut rest = data;

    // 第二步：逐行切分（0x0A 不会出现在 UTF-8/GBK 多字节字符的中间字节里，可安全切分）。
    loop {
        match rest.iter().position(|&byte| byte == b'\n') {
            Some(end) => {
                out.push_str(&decode_line(&rest[..end]));
                out.push('\n');
                rest = &rest[end + 1..];
            }
            None => {
                out.push_str(&decode_line(rest));
                break;
            }
        }
    }
    out
}

/// 解码单行字节。
///
/// 规则：合法 UTF-8（含纯 ASCII）原样保留；否则按 GBK（CP936）解码；
/// GBK 解码出现非法 / 不完整字节时，退回 UTF-8 lossy（U+FFFD）兜底。
/// 参数：`line` 一行字节（不含 `\n`）。
/// 返回：解码后的文本，不 panic。
fn decode_line(line: &[u8]) -> String {
    // 第一步：合法 UTF-8 / 纯 ASCII 快路径，原样保留。
    if let Ok(text) = std::str::from_utf8(line) {
        return text.to_string();
    }

    // 第二步：按 GBK 严格解码，整行零错误才算成功。
    if let Some(text) = gbk_decode_exact(line) {
        return text;
    }

    // 第三步：兜底 —— UTF-8 lossy，非法字节替换成 U+FFFD。
    String::from_utf8_lossy(line).into_owned()
}

/// 用 GBK（CP936）严格解码一段字节。
///
/// 参数：`bytes` 待解码字节。
/// 返回：`Some(文本)` 表示整段都能按 GBK 完整解码；含非法或不完整字节时返回 `None`。
fn gbk_decode_exact(bytes: &[u8]) -> Option<String> {
    // 第一步：调 encoding_rs 的 GBK 解码器（WHATWG 映射，等价 CP936 / GB18030 的 GBK 子集）。
    let (decoded, had_errors) = encoding_rs::GBK.decode_without_bom_handling(bytes);

    // 第二步：只要出现替换（非法 / 不完整字节）就判失败，交给调用方兜底。
    if had_errors {
        return None;
    }
    Some(decoded.into_owned())
}

#[cfg(test)]
mod tests {
    use super::TailBuffer;

    /// GBK 编码的「警告」（用于测试常量，值由 `"警告".encode("gbk")` 得到）。
    const GBK_WARNING: &[u8] = &[0xbe, 0xaf, 0xb8, 0xe6];
    /// GBK 编码的「拒绝访问」。
    const GBK_ACCESS_DENIED: &[u8] = &[0xbe, 0xdc, 0xbe, 0xf8, 0xb7, 0xc3, 0xce, 0xca];

    #[test]
    fn keeps_everything_when_under_limit() {
        let mut buffer = TailBuffer::new(64);
        buffer.append(b"hello ");
        buffer.append(b"world");
        assert!(!buffer.is_truncated());
        assert_eq!(buffer.render(), "hello world");
        assert_eq!(buffer.dropped_bytes(), 0);
    }

    #[test]
    fn keeps_the_tail_and_marks_dropped_bytes() {
        let mut buffer = TailBuffer::new(10);
        buffer.append(b"0123456789ABCDEF");
        // 最后 10 字节 = "6789ABCDEF"，丢弃 6 字节。
        assert_eq!(buffer.retained(), b"6789ABCDEF");
        assert_eq!(buffer.dropped_bytes(), 6);
        let rendered = buffer.render();
        assert!(rendered.starts_with("[truncated 6 bytes]"), "{rendered}");
        assert!(rendered.ends_with("6789ABCDEF"), "{rendered}");
    }

    #[test]
    fn single_oversized_chunk_keeps_only_its_tail() {
        let mut buffer = TailBuffer::new(4);
        buffer.append(b"aa");
        buffer.append(b"bbbbbbbb");
        assert_eq!(buffer.retained(), b"bbbb");
        assert_eq!(buffer.dropped_bytes(), 6);
    }

    #[test]
    fn truncation_never_splits_a_utf8_character() {
        // 每个中文字符 3 字节；上限 4 字节会切在字符中间。
        let mut buffer = TailBuffer::new(4);
        buffer.append("中文".as_bytes());
        let rendered = buffer.render();
        // 不出现替换字符，且正文是完整的「文」。
        assert!(!rendered.contains('\u{FFFD}'), "{rendered}");
        assert!(rendered.ends_with('文'), "{rendered}");
    }

    #[test]
    fn invalid_utf8_falls_back_to_lossy() {
        let mut buffer = TailBuffer::new(16);
        buffer.append(&[0x80, 0xff, 0xfe]);
        let rendered = buffer.render();
        assert!(rendered.contains('\u{FFFD}'), "{rendered}");
    }

    #[test]
    fn dropped_bytes_accumulate_across_appends() {
        let mut buffer = TailBuffer::new(5);
        for chunk in [b"abc".as_slice(), b"def", b"ghi"] {
            buffer.append(chunk);
        }
        // 总共 9 字节，保留 5，丢弃 4。
        assert_eq!(buffer.retained(), b"efghi");
        assert_eq!(buffer.dropped_bytes(), 4);
    }

    #[test]
    fn gbk_line_decodes_to_chinese() {
        // 整段是 GBK 字节（Windows 中文命令输出）：应还原成中文而不是乱码。
        let mut buffer = TailBuffer::new(256);
        buffer.append(GBK_WARNING);
        buffer.append(b": ");
        buffer.append(GBK_ACCESS_DENIED);
        buffer.append(b"\r\n");
        assert_eq!(buffer.render(), "警告: 拒绝访问\r\n");
        assert_eq!(buffer.render_body(), "警告: 拒绝访问\r\n");
    }

    #[test]
    fn valid_utf8_chinese_is_untouched() {
        // 合法 UTF-8 中文（MSYS2 工具输出）：保持原样，不走 GBK。
        let mut buffer = TailBuffer::new(256);
        buffer.append("警告: 拒绝访问\n".as_bytes());
        assert_eq!(buffer.render(), "警告: 拒绝访问\n");
        assert_eq!(buffer.render_body(), "警告: 拒绝访问\n");
    }

    #[test]
    fn mixed_utf8_and_gbk_lines_each_decode_correctly() {
        // 模拟 `echo 中文; icacls ...`：第一行 UTF-8，第二行 GBK，第三行纯 ASCII。
        let mut buffer = TailBuffer::new(256);
        buffer.append("中文输出 OK\n".as_bytes());
        buffer.append(GBK_ACCESS_DENIED);
        buffer.append(b"\n");
        buffer.append(b"done\n");
        let expected = "中文输出 OK\n拒绝访问\ndone\n";
        assert_eq!(buffer.render(), expected);
        assert_eq!(buffer.render_body(), expected);
    }

    #[test]
    fn truncated_gbk_tail_still_decodes_and_keeps_marker() {
        // GBK 的「拒绝访问」共 8 字节；上限 5 字节会切在「拒」的中间。
        let mut buffer = TailBuffer::new(5);
        buffer.append(GBK_ACCESS_DENIED);
        assert_eq!(buffer.dropped_bytes(), 3);
        let rendered = buffer.render();
        assert!(rendered.starts_with("[truncated 3 bytes]\n"), "{rendered}");
        assert_eq!(rendered, "[truncated 3 bytes]\n访问");
        assert!(!rendered.contains('\u{FFFD}'), "{rendered}");
    }

    #[test]
    fn truncated_mixed_lines_keep_tail_decodable() {
        // GBK「警告」+ 换行 + GBK「拒绝访问」+ 换行；上限 9 字节保留尾部完整行。
        let mut buffer = TailBuffer::new(9);
        buffer.append(GBK_WARNING);
        buffer.append(b"\n");
        buffer.append(GBK_ACCESS_DENIED);
        buffer.append(b"\n");
        let rendered = buffer.render();
        assert!(rendered.starts_with("[truncated 5 bytes]\n"), "{rendered}");
        assert!(rendered.ends_with('\n'), "{rendered}");
        assert!(!rendered.contains('\u{FFFD}'), "{rendered}");
        // 尾部一定包含完整的「拒绝访问」。
        assert!(rendered.contains("拒绝访问"), "{rendered}");
    }

    #[test]
    fn orphan_bytes_do_not_panic() {
        // 孤立 GBK 首字节 + 非法字节：不能 panic，也不能当成有效字符。
        let mut buffer = TailBuffer::new(64);
        buffer.append(b"head\n");
        buffer.append(&[0xb8]);
        let rendered = buffer.render();
        assert!(rendered.starts_with("head\n"), "{rendered}");
        assert!(rendered.contains('\u{FFFD}'), "{rendered}");

        // 截断到只剩半个 GBK 字符（1 个尾字节）：对齐失败就丢弃该不完整前缀。
        let mut tiny = TailBuffer::new(1);
        tiny.append(&[0xbe, 0xaf, 0xb8]);
        let tiny_rendered = tiny.render();
        assert!(
            tiny_rendered.starts_with("[truncated 2 bytes]\n"),
            "{tiny_rendered}"
        );
        assert!(!tiny_rendered.contains('\u{FFFD}'), "{tiny_rendered}");
    }

    #[test]
    fn ascii_fast_path_is_unchanged() {
        // 纯 ASCII：快路径直接原样返回，不经过 GBK。
        let mut buffer = TailBuffer::new(64);
        buffer.append(b"line1\nline2\r\n");
        assert_eq!(buffer.render(), "line1\nline2\r\n");
        assert!(!buffer.render().contains('\u{FFFD}'));
    }
}
