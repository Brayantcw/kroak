pub fn to_milli(cores: f64) -> u32 {
    // Rounded up like `kubectl top`. The nudge absorbs floating point noise.
    (cores * 1000.0 - 1e-6).ceil().max(0.0) as u32
}

pub fn to_mib(bytes: f64) -> u32 {
    (bytes / 1048576.0) as u32
}

pub fn cpu(q: &str) -> u32 {
    to_milli(quantity(q))
}

pub fn memory(q: &str) -> u32 {
    to_mib(quantity(q))
}

/// A Kubernetes quantity such as `250m`, `1.5Gi` or `1e3`. Unreadable ones count as 0.
pub fn quantity(q: &str) -> f64 {
    const UNITS: [(&str, f64); 16] = [
        ("Ki", 1024.0),
        ("Mi", 1048576.0),
        ("Gi", 1073741824.0),
        ("Ti", 1099511627776.0),
        ("Pi", 1125899906842624.0),
        ("Ei", 1152921504606846976.0),
        ("n", 1e-9),
        ("u", 1e-6),
        ("m", 1e-3),
        ("k", 1e3),
        ("M", 1e6),
        ("G", 1e9),
        ("T", 1e12),
        ("P", 1e15),
        ("E", 1e18),
        ("", 1.0),
    ];
    let hit = UNITS.iter().find_map(|(unit, by)| Some(q.strip_suffix(unit)?.parse::<f64>().ok()? * by));
    hit.unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantities() {
        for (q, want) in [("250m", 250), ("2", 2000), ("1.5", 1500), ("123456789n", 124), ("1u", 1), ("0", 0), ("", 0)]
        {
            assert_eq!(cpu(q), want, "{q}");
        }
        for (q, want) in [("128Mi", 128), ("1048576Ki", 1024), ("1.5Gi", 1536), ("1e9", 953), ("1G", 953), ("x", 0)] {
            assert_eq!(memory(q), want, "{q}");
        }
    }
}
