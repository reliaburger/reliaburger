//! Sizes as people read them.
//!
//! One place for the byte formatting that `relish volumes`, `relish wtf` and
//! a cancelled move's reason share, so the leader's move planner doesn't
//! depend on a CLI module for it (#3138).

/// Bytes as a short human size, in powers of 1,024 like `size = "10Gi"`.
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_in_powers_of_two() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(3 << 30), "3.0 GiB");
        assert_eq!(format_bytes(1536), "1.5 KiB");
    }
}
