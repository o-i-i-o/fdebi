//! dpkg 版本号比较,与 `dpkg --compare-versions` 语义逐字对齐。
//! 实现为 dpkg verrevcmp 的直译(参考 dpkg 源码 lib/dpkg/parsehelp.c)。
//! 正确性由差分测试保证:oracle 为 dpkg 本体(见 diff-tests/)。

use std::cmp::Ordering;

/// dpkg 字符序:'~' 最小,字母次之,其余符号最大;缺失视为 0
fn order(c: Option<u8>) -> i32 {
    match c {
        None => 0,
        Some(b'~') => -1,
        Some(c) if c.is_ascii_digit() => 0, // 非数字段中不会出现
        Some(c) if c.is_ascii_alphabetic() => c as i32,
        Some(c) => c as i32 + 256,
    }
}

/// 交替比较非数字段(按字符序)与数字段(去前导零后逐位比较)
fn verrevcmp(mut a: &[u8], mut b: &[u8]) -> Ordering {
    while !a.is_empty() || !b.is_empty() {
        let mut first_diff = 0i32;

        while (!a.is_empty() && !a[0].is_ascii_digit()) || (!b.is_empty() && !b[0].is_ascii_digit())
        {
            let d = order(a.first().copied()) - order(b.first().copied());
            if d != 0 {
                return d.cmp(&0);
            }
            a = &a[1..];
            b = &b[1..];
        }

        while a.first() == Some(&b'0') {
            a = &a[1..];
        }
        while b.first() == Some(&b'0') {
            b = &b[1..];
        }
        while a.first().is_some_and(|c| c.is_ascii_digit())
            && b.first().is_some_and(|c| c.is_ascii_digit())
        {
            if first_diff == 0 {
                first_diff = a[0] as i32 - b[0] as i32;
            }
            a = &a[1..];
            b = &b[1..];
        }
        if a.first().is_some_and(|c| c.is_ascii_digit()) {
            return Ordering::Greater;
        }
        if b.first().is_some_and(|c| c.is_ascii_digit()) {
            return Ordering::Less;
        }
        if first_diff != 0 {
            return first_diff.cmp(&0);
        }
    }
    Ordering::Equal
}

/// 拆 epoch:首个 ':' 前若全为数字则为 epoch,否则整体无 epoch
fn split_epoch(v: &str) -> (u64, &str) {
    if let Some(pos) = v.find(':') {
        let head = &v[..pos];
        if !head.is_empty() && head.bytes().all(|c| c.is_ascii_digit()) {
            return (head.parse().unwrap_or(0), &v[pos + 1..]);
        }
    }
    (0, v)
}

/// 拆 debian revision:最后一个 '-' 之后,缺省视为 "0"
fn split_revision(v: &str) -> (&str, &str) {
    match v.rfind('-') {
        Some(p) => (&v[..p], &v[p + 1..]),
        None => (v, "0"),
    }
}

/// 按 dpkg `parseversion` 规则校验版本号语法。
///
/// 合法形式为 `[epoch:]upstream[-revision]`:
/// - epoch 必须是全数字且能存入 dpkg 的整数类型;
/// - upstream 非空、以数字开头,只含字母数字与 `. + - ~`(有 epoch 时还允许 `:`);
/// - revision 若存在则非空,只含字母数字与 `. + ~`。
///
/// 非法版本号在 dpkg 侧会直接报语法错误;`cmp_version` 仍可对任意字符串
/// 给出顺序,但求解/安装前应先用本函数拒绝明显非法的输入。
pub fn version_is_valid(v: &str) -> bool {
    if v.is_empty() {
        return false;
    }
    let epoch_present = v.contains(':');
    let rest = match v.find(':') {
        Some(pos) => {
            let epoch = &v[..pos];
            if epoch.is_empty()
                || !epoch.bytes().all(|c| c.is_ascii_digit())
                || epoch.parse::<u32>().is_err()
            {
                return false;
            }
            &v[pos + 1..]
        }
        None => v,
    };
    let (upstream, revision) = match rest.rfind('-') {
        Some(pos) => (&rest[..pos], Some(&rest[pos + 1..])),
        None => (rest, None),
    };
    if upstream.is_empty() || !upstream.as_bytes()[0].is_ascii_digit() {
        return false;
    }
    for &c in upstream.as_bytes() {
        if c.is_ascii_alphanumeric() || matches!(c, b'.' | b'+' | b'-' | b'~') {
            continue;
        }
        if c == b':' && epoch_present {
            continue;
        }
        return false;
    }
    if let Some(rev) = revision {
        if rev.is_empty() {
            return false;
        }
        for &c in rev.as_bytes() {
            if c.is_ascii_alphanumeric() || matches!(c, b'.' | b'+' | b'~') {
                continue;
            }
            return false;
        }
    }
    true
}

/// 比较两个 Debian 版本号(对应 dpkg --compare-versions)
pub fn cmp_version(a: &str, b: &str) -> Ordering {
    let (epoch_a, rest_a) = split_epoch(a);
    let (epoch_b, rest_b) = split_epoch(b);
    let (up_a, rev_a) = split_revision(rest_a);
    let (up_b, rev_b) = split_revision(rest_b);
    epoch_a
        .cmp(&epoch_b)
        .then_with(|| verrevcmp(up_a.as_bytes(), up_b.as_bytes()))
        .then_with(|| verrevcmp(rev_a.as_bytes(), rev_b.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use Ordering::*;

    #[test]
    fn basics() {
        assert_eq!(cmp_version("1.0", "1.0"), Equal);
        assert_eq!(cmp_version("1.0", "2.0"), Less);
        assert_eq!(cmp_version("1.0~rc1", "1.0"), Less);
        assert_eq!(cmp_version("1.0", "1.0~rc1"), Greater);
        assert_eq!(cmp_version("1:0.9", "0.99"), Greater);
        assert_eq!(cmp_version("1.0-1", "1.0"), Greater);
        assert_eq!(cmp_version("1.0a", "1.0"), Greater);
        assert_eq!(cmp_version("01.0", "1.0"), Equal);
        assert_eq!(cmp_version("1.0", "1.0+b1"), Less);
    }

    #[test]
    fn version_syntax_validation() {
        for ok in [
            "1.0",
            "1.0-1",
            "1:2.3-4",
            "1.0~rc1",
            "1.0+b1",
            "0.0.0",
            "1:0",
            "2:1.0-1~exp1",
            "1.0-2-3",
        ] {
            assert!(version_is_valid(ok), "{ok} should be valid");
        }
        for bad in [
            "",
            "a1.0",          // upstream 不以数字开头
            "1:",            // 空 upstream
            ":1.0",          // 空 epoch
            "x:1.0",         // 非数字 epoch
            "1.0-",          // 空 revision
            "1.0_1",         // 非法字符
            "1.0:2",         // 无 epoch 时 upstream 不能含 ':'
            "1.0-1:2",       // revision 不能含 ':'
            "99999999999:1", // epoch 溢出
        ] {
            assert!(!version_is_valid(bad), "{bad} should be invalid");
        }
    }
}
