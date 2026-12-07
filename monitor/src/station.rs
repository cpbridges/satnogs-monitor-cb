use chrono::{DateTime, Duration, Utc};
use std::collections::HashMap;
use satnogs_network_client as snc;
use std::fmt;

use crate::job::Job;
use crate::sysinfo::SysInfo;

pub struct Station {
    pub info: snc::StationInfo,
    pub jobs: Vec<Job>,
    pub station_error: Option<String>,
    pub queue_error: Option<String>,
    pub queue_updated: Option<DateTime<Utc>>,
    pub details_error: Option<String>,
    pub recent: Result<Vec<snc::Observation>, String>,
    pub sys_info: SysInfo,
}

impl Station {
    pub fn new(info: snc::StationInfo) -> Self {
        Station {
            info,
            jobs: vec![],
            station_error: None,
            queue_error: None,
            queue_updated: None,
            details_error: None,
            recent: Ok(vec![]),
            sys_info: Default::default(),
        }
    }

    pub fn id(&self) -> u64 {
        self.info.id
    }

    pub fn name(&self) -> &str {
        &self.info.name
    }

    pub fn remove_finished_jobs(&mut self) {
        self.jobs
            .retain(|job| job.end() - Utc::now() > Duration::zero());
    }

    pub fn update_jobs(&mut self, jobs: Vec<snc::Job>) {
        let location = self.location();
        let mut old: HashMap<_, _> = self.jobs.drain(..).map(|job| (job.id(), job)).collect();
        self.jobs = jobs.into_iter().map(|job| match old.remove(&job.id) {
            Some(existing) if existing.job == job => existing,
            _ => Job::new(job, location),
        }).collect();
        self.remove_finished_jobs();
        self.jobs.sort_unstable_by_key(|job| (job.start(), job.id()));
        self.queue_updated = Some(Utc::now());
        self.queue_error = None;
    }

    pub fn update_details(&mut self, observations: Vec<snc::Observation>) {
        let mut observations: HashMap<_, _> = observations.into_iter()
            .map(|observation| (observation.id, observation)).collect();
        for job in &mut self.jobs {
            if let Some(observation) = observations.remove(&job.id()) {
                job.vessel.id = observation.norad_cat_id;
                job.observation = Some(observation);
            }
        }
        self.details_error = None;
    }

    pub fn location(&self) -> gpredict::Location {
        gpredict::Location {
            lat_deg: self.info.lat,
            lon_deg: self.info.lng,
            alt_m: self.info.altitude,
        }
    }

    pub fn update_sys_info(&mut self, sys_info: SysInfo) {
        self.sys_info = sys_info;
    }
}

impl fmt::Display for Station {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{} - {}", self.id(), self.name())
    }
}
