//! 读数里的数值格式，算法逐字对齐 aria2（`util::abbrevSize` / `util::secfmt`）：
//! 小数一律截断不进位，所以 1331MiB 显示为 `1.2GiB`——要的就是这个味道。

const UNITS: [&str; 4] = ["", "Ki", "Mi", "Gi"];

/// 字节数 → 带单位前缀的缩写，**不含** `B`（由调用方拼 `B` / `B/s`）：
/// `12Mi`、`9.2Mi`、`1008Ki`、`1023`。
pub fn abbrev_size(size: u64) -> String {
    let (mut t, mut rem, mut unit) = (size, 0u64, 0usize);
    while t >= 1024 && unit + 1 < UNITS.len() {
        rem = t % 1024;
        t /= 1024;
        unit += 1;
    }
    // 还没到最大单位就已达下一单位的九成：进位显示成 `0.9Mi` 而非 `944Ki`。
    if unit + 1 < UNITS.len() && t >= 922 {
        unit += 1;
        rem = t;
        t = 0;
    }
    let mut res = t.to_string();
    if t < 10 && unit > 0 {
        res.push('.');
        // 商必为个位数：rem < 1024。
        res.push((b'0' + (rem * 10 / 1024) as u8) as char);
    }
    res.push_str(UNITS[unit]);
    res
}

/// 秒 → `26s` / `2m3s` / `1h2m3s`；整点单位后的零分量省略（`2m` 不是 `2m0s`）。
pub fn secfmt(mut sec: u64) -> String {
    let whole = sec;
    let mut s = String::new();
    if sec >= 3600 {
        s.push_str(&format!("{}h", sec / 3600));
        sec %= 3600;
    }
    if sec >= 60 {
        s.push_str(&format!("{}m", sec / 60));
        sec %= 60;
    }
    if sec > 0 || whole == 0 {
        s.push_str(&format!("{sec}s"));
    }
    s
}

/// `100 * done / total`（整除）；total 未知（0）时没有百分比可言。
pub fn percent(done: u64, total: u64) -> Option<u64> {
    (total > 0).then(|| (100 * done as u128 / total as u128) as u64)
}

/// 任务序号 → aria2 风格的 6 位十六进制 GID（aria2 的 GID 是随机数，这里
/// 没有随机源可依，也不需要：GID 只用来在读数里指认任务）。
///
/// 在 24 位上做双射混合，所以序号不同则 GID 必不同、不需要查重：定宽下
/// 加常数、乘奇数都可逆；`x ^= x >> 12` 在移位 ≥ 位宽一半时是对合。
pub fn gid(index: usize) -> String {
    const M: u32 = 0x00ff_ffff;
    let mut x = (index as u32).wrapping_add(0x009e_3779) & M;
    x = x.wrapping_mul(0x2c1b_3c6d) & M;
    x ^= x >> 12;
    x = x.wrapping_mul(0x297a_2d39) & M;
    x ^= x >> 12;
    format!("{x:06x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn size_matches_aria2_abbrev() {
        assert_eq!(abbrev_size(0), "0");
        assert_eq!(abbrev_size(921), "921");
        // 922 起就进位显示成下一单位的 0.9
        assert_eq!(abbrev_size(1023), "0.9Ki");
        assert_eq!(abbrev_size(1024), "1.0Ki");
        assert_eq!(abbrev_size(1024 * 12), "12Ki");
        assert_eq!(abbrev_size(12 * 1024 * 1024), "12Mi");
        // 整数部分是个位数才带一位小数，且截断不进位
        assert_eq!(abbrev_size(9 * 1024 * 1024 + 768 * 1024), "9.7Mi");
        // 整数部分 ≥ 10 就没有小数：12.5MiB 显示为 12Mi
        assert_eq!(abbrev_size(12 * 1024 * 1024 + 512 * 1024), "12Mi");
        // 944KiB 已过 0.9 阈值 → 0.9Mi
        assert_eq!(abbrev_size(944 * 1024), "0.9Mi");
        // 阈值上下：921KiB 还是 921Ki，922KiB 进位成 0.9Mi
        assert_eq!(abbrev_size(921 * 1024), "921Ki");
        assert_eq!(abbrev_size(922 * 1024), "0.9Mi");
        assert_eq!(abbrev_size(9 * 1024), "9.0Ki");
        // 1331MiB 截断成 1.2Gi（aria2 同款）
        assert_eq!(abbrev_size(1331 * 1024 * 1024), "1.2Gi");
        // 最大单位不再进位，整数字段可以很大
        assert_eq!(abbrev_size(5000 * 1024 * 1024 * 1024), "5000Gi");
        assert_eq!(abbrev_size(u64::MAX), "17179869183Gi");
    }

    #[test]
    fn eta_matches_aria2_secfmt() {
        assert_eq!(secfmt(0), "0s");
        assert_eq!(secfmt(26), "26s");
        assert_eq!(secfmt(60), "1m");
        assert_eq!(secfmt(123), "2m3s");
        assert_eq!(secfmt(3600), "1h");
        assert_eq!(secfmt(3723), "1h2m3s");
        assert_eq!(secfmt(3720), "1h2m");
        assert_eq!(secfmt(3599), "59m59s");
        assert_eq!(secfmt(86400 + 60), "24h1m");
    }

    #[test]
    fn percent_truncates() {
        assert_eq!(percent(0, 100), Some(0));
        assert_eq!(percent(12, 120), Some(10));
        assert_eq!(percent(119, 120), Some(99));
        assert_eq!(percent(120, 120), Some(100));
        assert_eq!(percent(50, 0), None);
    }

    #[test]
    fn gid_is_six_hex_digits_and_unique() {
        let seen: HashSet<String> = (0..1_000_000).map(gid).collect();
        assert_eq!(seen.len(), 1_000_000);
        assert!(
            seen.iter()
                .all(|g| g.len() == 6 && g.chars().all(|c| c.is_ascii_hexdigit()))
        );
        // 看起来是乱的，不是顺序号
        assert_ne!(gid(0), "000000");
    }
}
