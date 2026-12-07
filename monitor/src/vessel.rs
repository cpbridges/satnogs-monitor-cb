use chrono::{DateTime, Utc};
use gpredict::{Location, Predict, Sat, Tle};

pub struct Vessel {
    pub footprint: Vec<(f64, f64)>,
    pub ground_track: Vec<(f64, f64)>,
    pub polar_track: Vec<(f64, f64)>,
    pub id: u64,
    pub qth: Location,
    sat: Sat,
    pub tle: Tle,
}

impl Vessel {
    pub fn new(
        id: u64,
        name: &str,
        tle1: &str,
        tle2: &str,
        qth: Location,
        aos: DateTime<Utc>,
        los: DateTime<Utc>,
    ) -> Self {
        let tle = Tle {
            name: name.to_string(),
            line1: tle1.to_string(),
            line2: tle2.to_string(),
        };

        let mut predict = Predict::new(&tle, &qth);
        let polar_track = calc_polar_track(&mut predict, aos, los);

        predict.update(None);

        Vessel {
            footprint: vec![],
            ground_track: vec![],
            polar_track,
            id,
            sat: predict.sat,
            tle,
            qth,
        }
    }

    pub fn name(&self) -> &str {
        &self.tle.name
    }

    pub fn sat(&self) -> &Sat {
        &self.sat
    }

    pub fn update_position(&mut self, orbits: u8) {
        let mut predict = Predict::new(&self.tle, &self.qth);
        predict.update(None);
        let update_ground_track =
            self.sat.orbit_nr != predict.sat.orbit_nr || self.ground_track.is_empty();
        self.sat = predict.sat;
        if update_ground_track {
            self.update_ground_track(orbits);
        }
        self.update_footprint();
    }

    pub fn update_footprint(&mut self) {
        self.footprint = visibility_contour(self.sat.lat_deg, self.sat.lon_deg, self.sat.alt_km, 0.0);
    }

    pub fn update_ground_track(&mut self, orbits: u8) {
        // get the current orbit number and go back in time to the start of the orbit
        // then go forward in time until the next orbit (or orgbit numbers)
        let mut predict = Predict::new(&self.tle, &self.qth);
        predict.update(None);

        let mut current_orbit = self.sat.orbit_nr;
        let this_orbit = current_orbit;
        let mut time = hifitime::Epoch::now().unwrap();

        while current_orbit == this_orbit {
            time = time - 10 * hifitime::Unit::Second;//time::Duration::seconds(10);
            predict.update(Some(time));
            current_orbit = predict.sat.orbit_nr;
        }

        current_orbit = this_orbit;
        self.ground_track.clear();
        while current_orbit < this_orbit + orbits as u64 {
            time = time + 10 * hifitime::Unit::Second;//time::Duration::seconds(10);
            predict.update(Some(time));
            self.ground_track
                .push((predict.sat.lon_deg, predict.sat.lat_deg));
            current_orbit = predict.sat.orbit_nr;
        }
    }
}

const MAX_POLAR_TRACK_SAMPLES: u64 = 2048;

fn polar_sample_times(aos: DateTime<Utc>, los: DateTime<Utc>) -> impl Iterator<Item = i64> {
    let start = aos.timestamp();
    let end = los.timestamp();
    let duration = (end - start).max(0) as u64;
    let step = duration.div_ceil(MAX_POLAR_TRACK_SAMPLES - 1).max(2);
    let intervals = duration.div_ceil(step);

    // Sample at two-second intervals when possible and include LOS exactly once.
    (0..intervals)
        .map(move |index| start + (index * step) as i64)
        .chain((los >= aos).then_some(end))
}

pub fn calc_polar_track(
    predict: &mut Predict,
    aos: DateTime<Utc>,
    los: DateTime<Utc>,
) -> Vec<(f64, f64)> {
    polar_sample_times(aos, los)
        .map(|timestamp| {
            predict.update(Some(hifitime::Epoch::from_unix_seconds(timestamp as f64)));
            (predict.sat.az_deg, predict.sat.el_deg)
        })
        .collect()
}

fn visibility_contour(lat: f64, lon: f64, altitude: f64, elevation: f64) -> Vec<(f64, f64)> {
    if !altitude.is_finite() || altitude <= 0.0 {
        return vec![];
    }
    let lat = lat.to_radians();
    let elevation = elevation.to_radians();
    let radius = (6378.137 / (6378.137 + altitude) * elevation.cos()).acos() - elevation;
    (0..360).map(|bearing| {
        let bearing = f64::from(bearing).to_radians();
        let boundary_lat = (lat.sin() * radius.cos()
            + lat.cos() * radius.sin() * bearing.cos()).clamp(-1.0, 1.0).asin();
        let delta_lon = (bearing.sin() * radius.sin() * lat.cos())
            .atan2(radius.cos() - lat.sin() * boundary_lat.sin());
        ((lon + delta_lon.to_degrees() + 180.0).rem_euclid(360.0) - 180.0, boundary_lat.to_degrees())
    }).collect()
}

#[cfg(test)]
mod footprint_tests {
    use super::{polar_sample_times, visibility_contour, MAX_POLAR_TRACK_SAMPLES};
    use chrono::{DateTime, Utc};

    #[test]
    fn polar_track_bounds_samples_and_keeps_pass_endpoints() {
        let start = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let end = DateTime::<Utc>::MAX_UTC;
        let samples: Vec<_> = polar_sample_times(start, end).collect();
        assert!(samples.len() <= MAX_POLAR_TRACK_SAMPLES as usize);
        assert_eq!(samples.first(), Some(&start.timestamp()));
        assert_eq!(samples.last(), Some(&end.timestamp()));
        assert!(samples.windows(2).all(|pair| pair[0] < pair[1]));

        let normal_end = start + chrono::Duration::seconds(5);
        assert_eq!(
            polar_sample_times(start, normal_end).collect::<Vec<_>>(),
            [0, 2, 4, 5].map(|offset| start.timestamp() + offset)
        );
        assert_eq!(polar_sample_times(start, start).count(), 1);
        assert_eq!(polar_sample_times(normal_end, start).count(), 0);
    }

    #[test]
    fn footprints_wrap_at_dateline_and_grow_with_altitude() {
        let low = visibility_contour(0.0, 179.0, 400.0, 0.0);
        let high = visibility_contour(0.0, 179.0, 800.0, 0.0);
        assert_eq!(low.len(), 360);
        assert!(low.iter().any(|point| point.0 < -150.0));
        assert!(low.iter().all(|point| (-180.0..180.0).contains(&point.0)));
        assert!(high[0].1 > low[0].1);
        assert!(visibility_contour(89.0, 0.0, 500.0, 10.0)
            .iter().all(|point| point.0.is_finite() && point.1.is_finite()));
    }
}
