use crate::vessel::Vessel;
use chrono::{DateTime, Utc};
use gpredict::{Location, Sat};
use satnogs_network_client as snc;

pub struct Job {
    pub(crate) job: snc::Job,
    pub observation: Option<snc::Observation>,
    pub vessel: Vessel,
}

impl Job {
    pub fn new(job: snc::Job, qth: Location) -> Self {
        Job {
            vessel: Vessel::new(
                job.norad_cat_id.unwrap_or_default(),
                &job.tle0,
                &job.tle1,
                &job.tle2,
                qth,
                job.start,
                job.end,
            ),
            job,
            observation: None,
        }
    }

    pub fn id(&self) -> u64 {
        self.job.id
    }

    pub fn frequency_mhz(&self) -> f64 {
        self.job.frequency as f64 / 1_000_000.0
    }

    pub fn satellite_key(&self) -> (u64, String) {
        let id = self.vessel.id;
        (id, if id == 0 { self.vessel_name().to_owned() } else { String::new() })
    }

    pub fn vessel_name(&self) -> &str {
        &self.vessel.name()
    }

    pub fn start(&self) -> DateTime<Utc> {
        self.job.start
    }

    pub fn end(&self) -> DateTime<Utc> {
        self.job.end
    }

    pub fn mode(&self) -> &str {
        &self.job.mode
    }

    pub fn update_position(&mut self, orbits: u8) {
        self.vessel.update_position(orbits);
    }

    pub fn update_ground_track(&mut self, orbits: u8) {
        self.vessel.update_ground_track(orbits);
    }

    pub fn sat(&self) -> &Sat {
        self.vessel.sat()
    }
}
