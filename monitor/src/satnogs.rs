use crate::event::Event;
use chrono::{Duration, Utc};
use log::{error, warn};
use satnogs_db_client::Satellite;
use satnogs_network_client::{Job, Observation, ObservationFilter, StationInfo};
use std::sync::mpsc::{sync_channel, SendError, SyncSender};
use std::thread;

pub enum Data {
    Jobs(u64, Result<Vec<Job>, String>),
    Health(u64, Result<StationInfo, String>),
    Details(u64, Result<Vec<Observation>, String>),
    Recent(u64, Result<Vec<Observation>, String>),
    Active(Observation),
    Satellite(Satellite),
}

pub enum Command {
    GetJobs(u64),
    GetHealth(u64),
    GetActive(u64),
    GetSatellite(String),
}

pub struct Connection {
    command_tx: SyncSender<Command>,
}

impl Connection {
    pub fn new(data_tx: SyncSender<Event>, api_endpoint: String, db_api_endpoint: String) -> Self {
        let (command_tx, command_rx) = sync_channel(100);
        thread::spawn(move || {
            let mut client = satnogs_network_client::Client::new(&api_endpoint).unwrap();
            let mut db_client = satnogs_db_client::Client::new(&db_api_endpoint).unwrap();

            while let Ok(command) = command_rx.recv() {
                match command {
                    Command::GetActive(id) => {
                        match client.observation(id) {
                            Ok(observation) => { let _ = data_tx.send(Event::CommandResponse(Data::Active(observation))); }
                            Err(err) => error!("Active observation {}: {}", id, err),
                        }
                    }
                    Command::GetHealth(id) => {
                        let result = client.station_info(id).map_err(|e| e.to_string());
                        let _ = data_tx.send(Event::CommandResponse(Data::Health(id, result)));
                    }
                    Command::GetJobs(id) => {
                        let result = client.jobs(id).map_err(|e| e.to_string());
                        let has_jobs = result.as_ref().is_ok_and(|jobs| !jobs.is_empty());
                        let _ = data_tx.send(Event::CommandResponse(Data::Jobs(id, result)));
                        let now = Utc::now();
                        if has_jobs {
                            let filter = ObservationFilter::new().ground_station(id)
                                .start(now - Duration::hours(2));
                            let result = client.observations(&filter).map_err(|e| e.to_string());
                            let _ = data_tx.send(Event::CommandResponse(Data::Details(id, result)));
                        }
                        let filter = ObservationFilter::new().ground_station(id).end(now);
                        let result = client.observations_limit(&filter, 10).map_err(|e| e.to_string());
                        let _ = data_tx.send(Event::CommandResponse(Data::Recent(id, result)));
                    }
                    Command::GetSatellite(id) => {
                        db_client
                            .satellite(id)
                            .and_then(|satellite| {
                                data_tx
                                    .send(Event::CommandResponse(Data::Satellite(satellite)))
                                    .unwrap_or_else(|e| {
                                        error!("Failed to send Data::Satellite response: {}", e)
                                    });
                                Ok(())
                            })
                            .unwrap_or_else(|e| error!("Failed to get satellite: {}", e));
                    }
                }
            }

            warn!("Command channel closed");
        });

        Self { command_tx }
    }

    pub fn send(&mut self, command: Command) -> Result<(), SendError<Command>> {
        self.command_tx.send(command)
    }
}
