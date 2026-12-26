use super::quantities::quantity;

pub fn terminal(phase: &str) -> bool {
    matches!(phase, "Succeeded" | "Failed")
}

/// Compute one resource at a time, in base units. Round only after aggregation.
pub fn reserved(
    init: impl Iterator<Item = (bool, f64)>,
    containers: impl Iterator<Item = f64>,
    whole: f64,
    overhead: &str,
) -> f64 {
    let mut sidecars = 0.0;
    let mut peak = 0.0_f64;
    for (restartable, value) in init {
        let step = sidecars + value;
        peak = peak.max(step);
        if restartable {
            sidecars = step;
        }
    }
    let base = if whole > 0.0 { whole } else { peak.max(sidecars + containers.sum::<f64>()) };
    base + quantity(overhead)
}
