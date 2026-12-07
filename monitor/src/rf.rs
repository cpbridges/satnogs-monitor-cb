use std::fs::OpenOptions;
use std::io::{self, Write};

#[derive(Clone, Copy)]
pub struct Levels {
    pub peak: f32,
    pub noise: f32,
    pub snr: f32,
}

pub fn levels(frequencies: &[f32], powers: &[f32], center: f64, half_width: f64) -> Option<Levels> {
    let mut peak = f32::NEG_INFINITY;
    let mut noise = Vec::new();
    for (&offset, &power) in frequencies.iter().zip(powers) {
        if !power.is_finite() {
            continue;
        }
        let delta = (f64::from(offset) - center).abs();
        if delta <= half_width {
            peak = peak.max(power);
        } else if delta >= 2.0 * half_width {
            noise.push(power);
        }
    }
    if !peak.is_finite() || noise.len() < 8 {
        return None;
    }
    let midpoint = noise.len() / 2;
    let (_, noise, _) = noise.select_nth_unstable_by(midpoint, f32::total_cmp);
    Some(Levels { peak, noise: *noise, snr: peak - *noise })
}

pub fn append(directory: &str, id: u64, seconds: i64, center: f64, levels: Levels) -> io::Result<()> {
    let path = std::path::Path::new(directory).join(format!("snr-{id}.csv"));
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    if file.metadata()?.len() == 0 {
        writeln!(file, "logged_utc,fft_elapsed_us,window_offset_hz,peak_db,noise_db,peak_over_noise_db")?;
    }
    writeln!(file, "{},{seconds},{center:.1},{:.2},{:.2},{:.2}",
        chrono::Utc::now().to_rfc3339(), levels.peak, levels.noise, levels.snr)
}

#[cfg(test)]
mod tests {
    use super::levels;

    #[test]
    fn rejects_out_of_window_peak_and_missing_noise() {
        let frequencies: Vec<_> = (-20..=20).map(|i| (i * 1000) as f32).collect();
        let mut power = vec![-80.0; frequencies.len()];
        power[22] = -53.0;
        power[39] = -20.0;
        let levels = levels(&frequencies, &power, 0.0, 3000.0).unwrap();
        assert_eq!((levels.peak, levels.noise, levels.snr), (-53.0, -80.0, 27.0));
        assert!(super::levels(&frequencies, &power, 0.0, 20_000.0).is_none());
    }
}
