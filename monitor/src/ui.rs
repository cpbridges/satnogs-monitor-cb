use anyhow::bail;
use anyhow::Context as _;
use chrono::prelude::*;
use circular_queue::CircularQueue;
use log::{debug, trace};
use lru::LruCache;
use satnogs_network_client::Client;
use signal_hook::consts::signal::SIGWINCH;
use signal_hook::iterator::Signals;
use termion::input::{MouseTerminal, TermRead};
use termion::raw::{IntoRawMode, RawTerminal};
use tui::backend::*;
use tui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use tui::style::{Color, Style};
use tui::symbols::DOT;
use tui::widgets::canvas::{Canvas, Context, Line, Map, MapResolution, Points};
use tui::widgets::{Block, Borders, Paragraph, Text, Widget};
use tui::Frame;
use tui::Terminal;

use tui::widgets::{Axis, Chart, Dataset, Marker};

use std::f64::consts;
use std::io;
use std::num::NonZeroUsize;
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::thread;
use std::time::Instant;

use crate::event::Event;
use crate::job::Job;
use crate::satnogs;
use crate::settings::Settings;
use crate::state::State;
use crate::station::Station;
use crate::widgets::{InfoBar, Waterfall, WaterfallLegend};

use crate::Result;

const COL_LIGHT_BG: Color = Color::DarkGray;
const COL_DARK_CYAN: Color = Color::DarkGray;
const COL_WHITE: Color = Color::White;

type LogQueue = CircularQueue<(DateTime<Utc>, log::Level, String)>;
type TermBackend = TermionBackend<MouseTerminal<RawTerminal<io::Stdout>>>;

#[derive(Clone, Copy, PartialEq)]
enum Footprints { Off, Selected, All }

impl Footprints {
    fn next(self) -> Self {
        match self { Self::Off => Self::Selected, Self::Selected => Self::All, Self::All => Self::Off }
    }
    fn label(self) -> &'static str {
        match self { Self::Off => "OFF", Self::Selected => "SELECTED", Self::All => "ALL" }
    }
}

fn scheduled_satellites(station: &Station) -> Vec<&Job> {
    let mut seen = std::collections::HashSet::new();
    station.jobs.iter().filter(|job| seen.insert(job.satellite_key())).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RfPlot {
    Off,
    Spectrum,
    Waterfall,
}

impl RfPlot {
    fn toggle(self, requested: Self) -> Self {
        if self == requested { Self::Off } else { requested }
    }
}

pub struct Ui {
    events: Receiver<Event>,
    logs: LogQueue,
    last_job_update: std::time::Instant,
    network: satnogs::Connection,
    sender: SyncSender<Event>,
    settings: Settings,
    show_logs: bool,
    show_tracks: bool,
    footprints: Footprints,
    selected_satellite: usize,
    center_hz: f64,
    spectrum_live: bool,
    rf_plot: RfPlot,
    fft_last: Option<Instant>,
    fft_rate: f64,
    fft_gap: f64,
    fft_rows: u64,
    levels: Option<crate::rf::Levels>,
    best_snr: Option<f32>,
    snr_dir: Option<String>,
    doppler_corrected: bool,
    show_recent: bool,
    show_diagnostics: bool,
    shutdown: bool,
    size: Rect,
    state: State,
    terminal: Terminal<TermBackend>,
    ticks: u32,
    waterfall_data: Vec<(i64, Vec<f32>)>,
    waterfall_frequencies: Vec<f32>,
    waterfall_obs_id: u64,
    satellite_name_cache: LruCache<u64, (Instant, Option<String>)>,
}

impl Ui {
    pub fn new(settings: Settings, _client: Client, state: State) -> Result<Self> {
        let (sender, reciever) = sync_channel(100);

        // Must be called before any threads are launched
        let winch_send = sender.clone();
        let mut signals = Signals::new(&[SIGWINCH])
            .context("couldn't register resize signal handler")?;
        thread::spawn(move || {
            for _ in signals.forever() {
                let _ = winch_send.send(Event::Resize);
            }
        });

        let input_send = sender.clone();
        thread::spawn(move || {
            for event in ::std::io::stdin().events() {
                if let Ok(ev) = event {
                    let _ = input_send.send(Event::Input(ev));
                }
            }
        });

        let tick_send = sender.clone();
        thread::spawn(move || {
            while tick_send.send(Event::Tick).is_ok() {
                thread::sleep(std::time::Duration::new(1, 0));
            }
        });

        let stdout = io::stdout()
            .into_raw_mode()
            .context("failed to put stdout into raw mode")?;
        let stdout = MouseTerminal::from(stdout);
        let backend = TermionBackend::new(stdout);
        let mut terminal = Terminal::new(backend).context("failed to create terminal")?;

        // Fail gracefully, when Terminal size is below 115 x 32
        let size = terminal.size().context("failed to get terminal size")?;
        if size.width < 115 || size.height < 32 {
            bail!("Terminal size is under 115 columns or 32 lines");
        }

        terminal.clear().context("failed to clear terminal")?;
        terminal.hide_cursor().context("failed to hide cursor")?;

        let footprints = if settings.ui.sat_footprint { Footprints::All } else { Footprints::Off };
        let rf_plot = if settings.ui.waterfall {
            RfPlot::Waterfall
        } else if settings.ui.spectrum_plot {
            RfPlot::Spectrum
        } else {
            RfPlot::Off
        };
        let ui = Self {
            events: reciever,
            last_job_update: std::time::Instant::now(),
            logs: CircularQueue::with_capacity(100),
            network: satnogs::Connection::new(
                sender.clone(),
                settings.api_endpoint.clone(),
                settings.db_api_endpoint.clone(),
            ),
            sender,
            settings,
            show_logs: false,
            show_tracks: true,
            footprints,
            selected_satellite: 0,
            center_hz: 0.0,
            spectrum_live: false,
            rf_plot,
            fft_last: None,
            fft_rate: 0.0,
            fft_gap: 0.0,
            fft_rows: 0,
            levels: None,
            best_snr: None,
            snr_dir: std::env::var("SATNOGS_SNR_DIR").ok(),
            doppler_corrected: std::env::var("SATNOGS_DOPPLER_MODE").as_deref() == Ok("corrected"),
            show_recent: false,
            show_diagnostics: false,
            shutdown: false,
            size: Rect::default(),
            state,
            terminal,
            ticks: 0,
            waterfall_obs_id: 0,
            waterfall_frequencies: vec![],
            waterfall_data: vec![],
            satellite_name_cache: LruCache::new(NonZeroUsize::new(10).unwrap()),
        };

        Ok(ui)
    }

    pub fn sender(&self) -> SyncSender<Event> {
        self.sender.clone()
    }

    fn next_station(&mut self) {
        self.state.next_station();
    }

    fn prev_station(&mut self) {
        self.state.prev_station();
    }

    fn draw(&mut self) -> Result<()> {
        let size = self
            .terminal
            .size()
            .context("Failed to get terminal size")?;
        if size.width < 115 || size.height < 32 {
            if self.size != size {
                use std::io::Write as _;
                let mut stdout = io::stdout().lock();
                write!(stdout, "{}{}Resize Terminal to at least 115 columns × 32 rows",
                    termion::clear::All, termion::cursor::Goto(1, 1))?;
                stdout.flush()?;
                self.size = size;
            }
            return Ok(());
        }
        if self.size != size {
            self.terminal.resize(size).context("Failed to resize terminal")?;
            self.terminal.clear().context("Failed to redraw after resize")?;
            self.size = size;
        }

        let rows = Layout::default()
            .direction(Direction::Vertical)
            .margin(0)
            .constraints([Constraint::Length(2), Constraint::Min(0)].as_ref())
            .split(self.size);

        let body = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(40), Constraint::Min(0)].as_ref())
            .split(rows[1]);

        let log_area = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(0), Constraint::Length(10)].as_ref())
            .split(self.size)[1];

        let station = self.state.get_active_station();

        let vessel_name = if let Some(job) = station.jobs.iter().next() {
            if let Some((time, result)) = self.satellite_name_cache.get(&job.vessel.id) {
                if let Some(vessel_name) = result {
                    vessel_name
                } else {
                    if job.vessel.id != 0 && time.elapsed().as_secs() >= 10 {
                        self.network
                            .send(satnogs::Command::GetSatellite(job.vessel.id.to_string()))
                            .unwrap();
                        self.satellite_name_cache
                            .push(job.vessel.id, (Instant::now(), None));
                    }
                    job.vessel_name()
                }
            } else if job.vessel.id != 0 {
                self.network
                    .send(satnogs::Command::GetSatellite(job.vessel.id.to_string()))
                    .unwrap();
                self.satellite_name_cache
                    .push(job.vessel.id, (Instant::now(), None));
                job.vessel_name()
            } else {
                job.vessel_name()
            }
        } else {
            "None"
        };

        let vessel_name = vessel_name.to_owned();

        let logs = &self.logs;
        let show_logs = self.show_logs;
        let show_tracks = self.show_tracks;
        let show_recent = self.show_recent;
        let show_diagnostics = self.show_diagnostics;
        let footprints = self.footprints;
        let satellites = scheduled_satellites(station);
        let selected = self.selected_satellite % satellites.len().max(1);
        let measured_job = station.jobs.iter().find(|job| job.id() == self.waterfall_obs_id);
        let expected_hz = measured_job.map(|job| self.expected_hz(job));
        let center_hz = self.center_hz;
        let spectrum_live = self.spectrum_live;
        let operations = self.operations_text(station, measured_job, satellites.get(selected).copied());
        let plot = self.rf_plot;
        let rot_thresholds = (
            self.settings.ui.rotator_warn,
            self.settings.ui.rotator_error,
        );
        let db_range = [self.settings.ui.db_min, self.settings.ui.db_max];
        let state = &self.state;
        let waterfall_data = &self.waterfall_data;
        let waterfall_frequencies = &self.waterfall_frequencies;
        let waterfall_zoom = self.settings.waterfall_zoom;

        self.terminal
            .draw(|mut f| {
                InfoBar::new(state)
                    .style(Style::default().fg(Color::White).bg(Color::DarkGray))
                    .block(Block::default())
                    .render(&mut f, rows[0]);

                let mut rect = render_station_view(&mut f, body[0], &station);
                rect = render_next_job_view(&mut f, rect, &station, &vessel_name);
                if let Some(job) = station.jobs.iter().next() {
                    rect = render_polar_plot(&mut f, rect, &job, state);
                }
                rect = render_satellite_view(&mut f, rect, state, rot_thresholds);
                rect = render_future_jobs_view(&mut f, rect, &station);

                // to create the rest of the border we add an empty paragraph
                Paragraph::new([].iter())
                    .block(
                        Block::default()
                            .borders(Borders::RIGHT)
                            .border_style(Style::default().fg(COL_DARK_CYAN)),
                    )
                    .render(&mut f, rect);

                // render main area on the right
                rect = body[1];
                if plot != RfPlot::Off && !waterfall_data.is_empty() && !waterfall_frequencies.is_empty() {
                    let area = Layout::default()
                        .direction(Direction::Vertical)
                        .constraints([Constraint::Percentage(50), Constraint::Min(0)].as_ref())
                        .split(rect);

                    match plot {
                        RfPlot::Spectrum => render_spectrum_plot(
                            &mut f, area[1], waterfall_frequencies, waterfall_data, db_range,
                            waterfall_zoom, center_hz, expected_hz, spectrum_live,
                        ),
                        RfPlot::Waterfall => render_waterfall(
                            &mut f, area[1], waterfall_frequencies, waterfall_data, db_range,
                        ),
                        RfPlot::Off => {}
                    }
                    rect = area[0];
                }

                let map_area = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([Constraint::Min(0), Constraint::Length(1)].as_ref())
                    .split(rect);
                let columns = Layout::default().direction(Direction::Horizontal)
                    .constraints([Constraint::Percentage(58), Constraint::Percentage(42)].as_ref())
                    .split(map_area[0]);
                render_map_view(&mut f, columns[0], station, &satellites, selected, show_tracks, footprints);
                if show_recent {
                    render_recent(&mut f, columns[1], station);
                } else if show_diagnostics {
                    render_diagnostics(&mut f, columns[1], station.id());
                } else {
                    render_panel(&mut f, columns[1], "Pass / RF / pointing", &operations);
                }
                let count = satellites.len();
                let toolbar = [Text::raw(format!(
                    "Spectrum {} [s]  Waterfall {} [w]  Tracks {} ({}) [g]  Jobs: {}  Footprints {} [f]  Select [ / ]  Results [o]  Client [d]  Refresh [r]",
                    if plot == RfPlot::Spectrum { "ON" } else { "OFF" },
                    if plot == RfPlot::Waterfall { "ON" } else { "OFF" },
                    if show_tracks { "ON" } else { "OFF" }, count,
                    if station.queue_error.is_some() {
                        format!("{} (stale)", station.jobs.len())
                    } else if station.queue_updated.is_none() {
                        "loading".to_owned()
                    } else {
                        station.jobs.len().to_string()
                    }, footprints.label()
                ))];
                Paragraph::new(toolbar.iter()).render(&mut f, map_area[1]);

                if show_logs {
                    render_log_view(&mut f, log_area, logs);
                }
            })
            .context("Failed to draw to terminal")?;

        Ok(())
    }

    fn handle_input(&mut self, event: &::termion::event::Event) {
        use termion::event::Event::*;
        use termion::event::Key::*;

        match *event {
            Key(Ctrl('c')) => self.shutdown = true,
            Key(Char('f')) => self.footprints = self.footprints.next(),
            Key(Char(']')) => self.selected_satellite = self.selected_satellite.wrapping_add(1),
            Key(Char('[')) => {
                let count = scheduled_satellites(self.state.get_active_station()).len();
                if count > 0 {
                    self.selected_satellite = (self.selected_satellite % count + count - 1) % count;
                }
            }
            Key(Char('g')) => self.show_tracks = !self.show_tracks,
            Key(Char('s')) => self.rf_plot = self.rf_plot.toggle(RfPlot::Spectrum),
            Key(Char('w')) => self.rf_plot = self.rf_plot.toggle(RfPlot::Waterfall),
            Key(Char('o')) => {
                self.show_recent = !self.show_recent;
                self.show_diagnostics = false;
            }
            Key(Char('d')) => {
                self.show_diagnostics = !self.show_diagnostics;
                self.show_recent = false;
            }
            Key(Char('r')) => {
                self.update_health();
                self.update_jobs();
            }
            Key(Ctrl('l')) => {
                if let Err(error) = self.terminal.clear() { log::error!("Redraw: {}", error); }
            }
            Key(Char('l')) => self.show_logs = !self.show_logs,
            Key(Char('\t')) => self.next_station(),
            Key(Ctrl('\t')) => self.prev_station(),
            Key(Char('q')) => self.shutdown = true,
            Key(Char('+')) => {
                if self.settings.waterfall_zoom < 10.0 {
                    self.settings.waterfall_zoom += 0.5;
                }
            }
            Key(Char('-')) => {
                if self.settings.waterfall_zoom > 1.0 {
                    self.settings.waterfall_zoom -= 0.5;
                }
            }
            Key(key) => {
                debug!("Key Event: {:?}", key);
            }
            _ => {}
        }
    }

    fn handle_event(&mut self, event: Event) {
        match event {
            Event::CommandResponse(data) => match data {
                satnogs::Data::Jobs(id, result) => {
                    match result {
                        Ok(mut jobs) => {
                            let active = self.waterfall_obs_id;
                            if self.spectrum_live && !jobs.iter().any(|job| job.id == active) {
                                if let Some(job) = self.state.stations[&id].jobs.iter().find(|job| job.id() == active) {
                                    jobs.push(job.job.clone());
                                }
                            }
                            self.state.update_jobs(id, jobs);
                        }
                        Err(err) => self.state.stations.get_mut(&id).unwrap().queue_error = Some(err),
                    }
                    self.state.update_vessel_position(self.settings.ui.ground_track_num);
                }
                satnogs::Data::Health(id, result) => {
                    let station = self.state.stations.get_mut(&id).unwrap();
                    match result {
                        Ok(info) => {
                            station.info = info;
                            station.station_error = None;
                        }
                        Err(err) => station.station_error = Some(err),
                    }
                }
                satnogs::Data::Details(id, result) => {
                    let station = self.state.stations.get_mut(&id).unwrap();
                    match result {
                        Ok(observations) => station.update_details(observations),
                        Err(err) => station.details_error = Some(err),
                    }
                    self.state.update_vessel_position(self.settings.ui.ground_track_num);
                }
                satnogs::Data::Active(observation) => {
                    if let Some(station) = self.state.stations.get_mut(&observation.ground_station) {
                        if !station.jobs.iter().any(|job| job.id() == observation.id) {
                            if let (Some(tle0), Some(tle1), Some(tle2), Some(frequency)) = (
                                &observation.tle0, &observation.tle1, &observation.tle2, observation.observation_frequency,
                            ) {
                                let mut job = Job::new(satnogs_network_client::Job {
                                    id: observation.id, start: observation.start, end: observation.end,
                                    ground_station: station.id(), norad_cat_id: Some(observation.norad_cat_id),
                                    tle0: tle0.clone(), tle1: tle1.clone(), tle2: tle2.clone(),
                                    frequency, mode: observation.transmitter_mode.clone().unwrap_or_default(),
                                    transmitter: observation.transmitter.clone(), baud: None,
                                }, station.location());
                                job.observation = Some(observation);
                                station.jobs.push(job);
                                station.jobs.sort_unstable_by_key(Job::start);
                                self.state.update_vessel_position(self.settings.ui.ground_track_num);
                            }
                        }
                    }
                }
                satnogs::Data::Recent(id, result) => {
                    self.state.stations.get_mut(&id).unwrap().recent = result;
                }
                satnogs::Data::Satellite(satellite) => {
                    self.satellite_name_cache.push(
                        satellite.norad_cat_id,
                        (Instant::now(), Some(satellite.name)),
                    );
                }
            },
            Event::Resize => debug!("Terminal size changed"),
            Event::Input(event) => {
                self.handle_input(&event);
            }
            Event::Log((level, message)) => {
                self.logs.push((Utc::now(), level, message));
            }
            Event::RotatorPosition(azimuth, elevation) => {
                self.state.rotator_position = Some((azimuth, elevation));
            }
            Event::SystemInfo(local_stations, sys_info) => {
                trace!("Got system info for stations {:?}", local_stations);
                for id in local_stations {
                    self.state
                        .stations
                        .entry(id)
                        .and_modify(|station| station.update_sys_info(sys_info.clone()));
                }
            }
            Event::Tick => {
                self.handle_tick();
            }
            Event::WaterfallCreated(obs_id, frequencies, center_hz) => {
                self.center_hz = center_hz;
                self.spectrum_live = true;
                self.fft_rows = 0;
                self.fft_rate = 0.0;
                self.fft_gap = 0.0;
                self.fft_last = None;
                self.levels = None;
                self.best_snr = None;
                self.waterfall_data.clear();
                self.waterfall_obs_id = obs_id;
                if !self.state.get_active_station().jobs.iter().any(|job| job.id() == obs_id) {
                    let _ = self.network.send(satnogs::Command::GetActive(obs_id));
                }
                self.waterfall_frequencies = frequencies;
            }
            Event::WaterfallData(seconds, data) => {
                let station = self.state.get_active_station();
                let expected = station.jobs.iter().find(|job| job.id() == self.waterfall_obs_id)
                    .map(|job| self.expected_hz(job) - self.center_hz);
                let now = Instant::now();
                let gap = self.fft_last.map(|last| (now - last).as_secs_f64());
                if let Some(gap) = gap.filter(|gap| *gap > 0.05) {
                    self.fft_rate = 1.0 / gap;
                    self.fft_gap = self.fft_gap.max(gap);
                }
                self.fft_rows += 1;
                self.levels = expected.and_then(|offset| crate::rf::levels(&self.waterfall_frequencies, &data, offset, 5000.0));
                if let Some(levels) = self.levels {
                    self.best_snr = Some(self.best_snr.map_or(levels.snr, |best| best.max(levels.snr)));
                    if let (Some(dir), Some(offset)) = (&self.snr_dir, expected) {
                        if let Err(error) = crate::rf::append(dir, self.waterfall_obs_id, seconds, offset, levels) {
                            log::error!("SNR log: {}", error);
                        }
                    }
                }
                self.fft_last = Some(now);
                if self.waterfall_data.len() >= 2048 {
                    self.waterfall_data.drain(..1024);
                }
                self.waterfall_data.push((seconds, data));
            }
            Event::WaterfallClosed(obs_id) if obs_id == self.waterfall_obs_id => {
                self.spectrum_live = false;
            }
            Event::WaterfallClosed(_) => {}
        }
    }

    fn expected_hz(&self, job: &Job) -> f64 {
        let nominal = job.job.frequency as f64;
        if self.doppler_corrected { nominal }
        else { nominal * (1.0 - job.sat().range_rate_km_sec / 299_792.458) }
    }

    fn operations_text(&self, station: &Station, measured: Option<&Job>, selected: Option<&Job>) -> String {
        let diagnostics = crate::diagnostics::read(station.id());
        let job = measured.or(selected).or_else(|| station.jobs.first());
        let mut text = String::new();
        if let Some(job) = job {
            text.push_str(&format!("#{} {}\nQueued in Network · AOS {} UTC\nLOS {} UTC\n",
                job.id(), job.vessel_name(), job.start().format("%H:%M:%S"), job.end().format("%H:%M:%S")));
            if let Some(event) = diagnostics.lines().find(|line| line.starts_with(&format!("Fetched #{} ", job.id()))) {
                text.push_str(event);
                text.push('\n');
            } else {
                text.push_str("Fetch acknowledgement unavailable\n");
            }
            if self.waterfall_obs_id == job.id() {
                text.push_str(if self.spectrum_live { "Receiving · live FFT\n" } else { "Reception ended · FFT held\n" });
            }
            let predicted = job.job.frequency as f64 * (1.0 - job.sat().range_rate_km_sec / 299_792.458);
            text.push_str(&format!("Predicted sky RF {:.6} MHz\nTarget AZ {:.1}° EL {:.1}°\n",
                predicted / 1e6, job.sat().az_deg, job.sat().el_deg));
            let point = self.state.rotator_position.or_else(|| {
                if diagnostics.starts_with("STALE") { return None; }
                let line = diagnostics.lines().find(|line| line.starts_with("Rotator measured "))?;
                let (_, numbers) = line.split_once("measured")?;
                let mut numbers = numbers.split_whitespace();
                Some((numbers.next()?.parse().ok()?, numbers.next()?.parse().ok()?))
            });
            if let Some((az, el)) = point {
                let az_error = ((az - job.sat().az_deg + 180.0).rem_euclid(360.0) - 180.0).abs();
                let el_error = (el - job.sat().el_deg).abs();
                text.push_str(&format!("Measured AZ {az:.1}° EL {el:.1}°\nError to target ΔAZ {az_error:.1}° ΔEL {el_error:.1}°\n"));
            } else {
                text.push_str("Measured rotator unavailable\n");
            }
        }
        if self.waterfall_obs_id != 0 {
            text.push_str(&format!("#{} {} · {} rows\n", self.waterfall_obs_id,
                if self.spectrum_live { "Receiving" } else { "Stream ended" }, self.fft_rows));
        }
        if let Some(age) = self.fft_last.map(|time| time.elapsed().as_secs_f64()) {
            let bin = self.waterfall_frequencies.get(1).zip(self.waterfall_frequencies.first())
                .map_or(0.0, |(hi, lo)| hi - lo);
            text.push_str(if self.doppler_corrected { "Expected RF: Doppler-corrected\n" }
                else { "Expected RF: uncorrected sky prediction\n" });
            text.push_str(&format!("FFT {:.1} rows/s · age {:.1}s\nLongest arrival gap {:.1}s · bin {:.1} Hz\n",
                self.fft_rate, age, self.fft_gap, bin));
        }
        if let Some(levels) = self.levels {
            text.push_str(&format!("Peak {:.1} · floor {:.1} dB\nPeak/floor {:.1} dB · max {:.1} dB\n",
                levels.peak, levels.noise, levels.snr, self.best_snr.unwrap_or(levels.snr)));
        }
        if let Ok(recent) = &station.recent {
            if let Some(obs) = recent.iter().find(|obs| obs.id == self.waterfall_obs_id).or(recent.first()) {
                text.push_str(&format!("Network result #{}: {}\n", obs.id, obs.status));
            }
        }
        for line in diagnostics.lines().filter(|line|
            line.starts_with("Upload") || line.starts_with("Pending upload") || line.starts_with("STALE")) {
            text.push_str(line);
            text.push('\n');
        }
        text
    }

    fn handle_tick(&mut self) {
        if self.last_job_update.elapsed().as_secs() >= self.settings.job_update_interval {
            self.update_jobs();
        }

        self.ticks += 1;
        if self.ticks % 5 == 0 {
            self.state
                .update_vessel_position(self.settings.ui.ground_track_num);
        }

        if self.ticks % 30 == 0 {
            self.update_health();
        }

        if self.ticks % 60 == 0 {
            for job in self.state.stations.values_mut() {
                job.remove_finished_jobs();
            }
        }
    }

    fn update_health(&mut self) {
        for id in self.state.stations.keys() {
            let _ = self.network.send(satnogs::Command::GetHealth(*id));
        }
    }

    fn update_jobs(&mut self) {
        trace!("Requesting jobs update");

        for id in self.state.stations.keys() {
            self.network.send(satnogs::Command::GetJobs(*id)).unwrap();
        }
        self.last_job_update = std::time::Instant::now();
    }

    pub fn run(mut self) -> Result<()> {
        use std::time::{Duration, Instant};

        self.update_health();
        self.update_jobs();
        self.draw()?;

        while let Ok(event) = self.events.recv() {
            self.handle_event(event);

            let start_instant = Instant::now();
            while let Some(remaining_time) =
                Duration::from_millis(16).checked_sub(start_instant.elapsed())
            {
                let event = match self.events.recv_timeout(remaining_time) {
                    Ok(ev) => ev,
                    Err(RecvTimeoutError::Timeout) => break,
                    Err(_) => {
                        self.shutdown = true;
                        break;
                    }
                };

                self.handle_event(event);
            }

            self.draw()?;

            if self.shutdown {
                self.terminal.clear()?;
                break;
            }
        }

        Ok(())
    }
}

fn render_waterfall<T: Backend>(
    t: &mut Frame<T>,
    rect: Rect,
    _frequencies: &[f32],
    data: &[(i64, Vec<f32>)],
    db_range: [f32; 2],
) {
    Waterfall::default()
        .data(data)
        .bounds(db_range)
        .block(
            Block::default()
                .title("Waterfall")
                .title_style(Style::default().fg(Color::Yellow))
                .borders(Borders::TOP)
                .border_style(Style::default().fg(Color::DarkGray)),
        )
        .legend(
            WaterfallLegend::default()
                .labels(&[
                    &format!("{:>4.0}", db_range[0]),
                    &format!("{:>4.0}", (db_range[0] + db_range[1]) / 2.0),
                    &format!("{:>4.0}", db_range[1]),
                ])
                .labels_style(Style::default().fg(Color::DarkGray)),
        )
        .render(t, rect);
}

fn render_spectrum_plot<T: Backend>(
    t: &mut Frame<T>, rect: Rect, frequencies: &[f32], data: &[(i64, Vec<f32>)],
    db_range: [f32; 2], zoom: f32, center_hz: f64, expected: Option<f64>, live: bool,
) {
    let mhz = |offset: f64| (center_hz + offset) / 1e6;
    let lower = mhz(f64::from(frequencies[0] / zoom));
    let upper = mhz(f64::from(frequencies[frequencies.len() - 1] / zoom));
    let points: Vec<_> = frequencies.iter().zip(&data.last().unwrap().1)
        .map(|(&x, &y)| (mhz(f64::from(x)), f64::from(y))).collect();
    let marker: Vec<_> = expected.into_iter().flat_map(|hz| (0..=20).map(move |i|
        (hz / 1e6, f64::from(db_range[0] + (db_range[1] - db_range[0]) * i as f32 / 20.0)))).collect();
    let labels = [format!("{lower:.6}"), format!("{:.6}", mhz(0.0)), format!("{upper:.6}")];
    Chart::default()
        .block(Block::default().title(&format!("Spectrum (x{zoom:.1}) {} · header RF MHz · yellow: expected",
            if live { "LIVE" } else { "HOLD" })).borders(Borders::TOP))
        .x_axis(Axis::default().title("Frequency (MHz)").bounds([lower, upper])
            .labels(&[&labels[0], &labels[1], &labels[2]]))
        .y_axis(
            Axis::default()
                .title("Power (dB)")
                .title_style(Style::default().fg(Color::DarkGray))
                .style(Style::default().fg(Color::DarkGray))
                .bounds([db_range[0] as f64, db_range[1] as f64])
                .labels(&[
                    &format!("{:>6.0}", db_range[0]),
                    &format!("{:>6.0}", (db_range[0] + db_range[1]) / 2.0),
                    &format!("{:>6.0}", db_range[1]),
                ])
                .labels_style(Style::default().fg(Color::DarkGray)),
        )
        .datasets(&[
            Dataset::default().marker(Marker::Braille).style(Style::default().fg(Color::Cyan)).data(&points),
            Dataset::default().marker(Marker::Braille).style(Style::default().fg(Color::Yellow)).data(&marker),
        ]).render(t, rect);
}

fn render_map_view<T: Backend>(
    t: &mut Frame<T>, rect: Rect, station: &Station, satellites: &[&Job], selected: usize,
    show_tracks: bool, footprints: Footprints,
) {
    let colors = [Color::Yellow, Color::Cyan, Color::LightMagenta, Color::LightGreen,
        Color::LightRed, Color::LightBlue, Color::White];
    let title = satellites.get(selected)
        .map_or_else(|| "Scheduled satellites".to_owned(), |job| format!("Selected: {}", job.vessel_name()));
    Canvas::default()
        .block(Block::default().title(&title).borders(Borders::ALL))
        .paint(|ctx| {
            ctx.draw(&Map { color: COL_LIGHT_BG, resolution: MapResolution::High });
            ctx.layer();
            for (index, job) in satellites.iter().enumerate() {
                let color = colors[index % colors.len()];
                if show_tracks {
                    ctx.draw(&Points { coords: &job.vessel.ground_track, color });
                }
                if footprints == Footprints::All || (footprints == Footprints::Selected && index == selected) {
                    ctx.draw(&Points { coords: &job.vessel.footprint, color });
                }
            }
            ctx.layer();
            for (index, job) in satellites.iter().enumerate() {
                ctx.print(job.sat().lon_deg, job.sat().lat_deg,
                    format!("{}─{}", if index == selected { "◆" } else { "■" }, job.vessel_name()),
                    colors[index % colors.len()]);
            }
            ctx.print(station.info.lng, station.info.lat, DOT, Color::LightCyan);
        })
        .x_bounds([-180.0, 180.0]).y_bounds([-90.0, 90.0]).render(t, rect);
}

fn render_polar_plot<T: Backend>(t: &mut Frame<T>, rect: Rect, job: &Job, state: &State) -> Rect {
    let area = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(rect.width / 2), Constraint::Min(0)].as_ref())
        .split(rect);

    Canvas::default()
        .paint(|ctx| {
            ctx.draw(&Line {
                x1: -100.0,
                y1: 0.0,
                x2: 100.0,
                y2: 0.0,
                color: COL_LIGHT_BG,
            });
            ctx.draw(&Line {
                x1: 0.0,
                y1: -100.0,
                x2: 0.0,
                y2: 100.0,
                color: COL_LIGHT_BG,
            });
            draw_arc(ctx, COL_LIGHT_BG, (0.0, 0.0), 100.0, 0.0, 360.0, 360);
            draw_arc(ctx, COL_LIGHT_BG, (0.0, 0.0), 100.0 / 3.0, 0.0, 360.0, 360);
            draw_arc(ctx, COL_LIGHT_BG, (0.0, 0.0), 200.0 / 3.0, 0.0, 360.0, 360);

            ctx.layer();
            ctx.print(-110.0, 0.0, "W", Color::Yellow);
            ctx.print(110.0, 0.0, "E", Color::Yellow);
            ctx.print(0.0, 120.0, "N", Color::Yellow);
            ctx.print(0.0, -110.0, "S", Color::Yellow);

            ctx.layer();
            let polar_track = &job
                .vessel
                .polar_track
                .iter()
                .map(|point| azel2xy(point))
                .collect::<Vec<(f64, f64)>>();

            let aos_point = polar_track.first();
            let los_point = polar_track.last();

            let points = Points {
                coords: polar_track,
                color: Color::Cyan,
            };
            ctx.draw(&points);

            if let Some((azimuth, elevation)) = state.rotator_position {
                let rotor = azel2xy(&(azimuth, elevation));
                ctx.print(
                    rotor.0 + 255.0 / rect.width as f64,
                    rotor.1,
                    "<",
                    Color::Yellow,
                );
                ctx.print(
                    rotor.0 - 250.0 / rect.width as f64,
                    rotor.1,
                    ">",
                    Color::Yellow,
                );
            }

            if let Some(aos_point) = aos_point {
                ctx.print(aos_point.0, aos_point.1, DOT, Color::Green);
            }

            if let Some(los_point) = los_point {
                ctx.print(los_point.0, los_point.1, DOT, Color::Red);
            }

            let now = Utc::now();
            if now >= job.start() && now <= job.end() {
                let position = azel2xy(&(job.sat().az_deg, job.sat().el_deg));
                ctx.print(position.0, position.1, "■", Color::LightRed);
            }
        })
        .x_bounds([-120.0, 120.0])
        .y_bounds([-120.0, 120.0])
        .block(
            Block::default()
                .borders(Borders::RIGHT)
                .border_style(Style::default().fg(COL_DARK_CYAN)),
        )
        .render(t, area[0]);

    area[1]
}

fn azel2xy(point: &(f64, f64)) -> (f64, f64) {
    let az = point.0.to_radians();
    let el = point.1.to_radians();

    let radius = 100.0 - (2.0 * 100.0 * el) / consts::PI;
    let x = radius * az.sin();
    let y = radius * az.cos();

    (x, y)
}

fn draw_arc(
    ctx: &mut Context,
    color: Color,
    center: (f64, f64),
    radius: f64,
    a_min: f64,
    a_max: f64,
    segments: usize,
) {
    let mut points = vec![];

    for segment in 0..=segments {
        let angle = a_min + (segment as f64 / segments as f64) * (a_max - a_min);
        points.push((
            center.0 + angle.cos() * radius,
            center.1 + angle.sin() * radius,
        ));
    }

    let points = Points {
        coords: &points.as_slice(),
        color,
    };

    ctx.draw(&points);
}

fn render_station_view<T: Backend>(t: &mut Frame<T>, rect: Rect, station: &Station) -> Rect {
    let mut lines = 6u16;
    let last_seen = station.info.last_seen
        .map(|time| format!("{} UTC", time.format("%H:%M:%S")))
        .unwrap_or_else(|| "unknown".to_owned());
    let mut station_info = vec![
        Text::styled("Station Status\n", Style::default().fg(Color::Yellow)),
        Text::raw(format!("Connected    {}\n", if station.info.is_connected { "YES" } else { "NO" })),
        Text::raw(format!("Scheduling   {}\n", if station.info.is_available { "AVAILABLE" } else { "UNAVAILABLE" })),
        Text::raw(format!("Testing      {}\n", if station.info.testing { "YES" } else { "NO" })),
        Text::raw(format!("Last seen    {}\n", last_seen)),
    ];
    if station.station_error.is_some() {
        station_info.push(Text::raw("Health refresh failed (last known)\n"));
        lines += 1;
    }

    let sys_info = &station.sys_info;
    if let Some(cpu_load) = &sys_info.cpu_load {
        let load = 100.0
            - cpu_load
                .iter()
                .fold(0.0, |acc, load| acc + load.idle * 100.0)
                / cpu_load.len() as f32;

        station_info.extend_from_slice(&[
            Text::styled("CPU          ", Style::default().fg(Color::Cyan)),
            Text::styled(format!("{:>19.1} ", load), Style::default().fg(COL_WHITE)),
            Text::styled("%\n", Style::default().fg(Color::LightGreen)),
        ]);
        lines += 1;
    }

    if let Some(temp) = sys_info.cpu_temp {
        station_info.extend_from_slice(&[
            Text::styled("CPU Temp     ", Style::default().fg(Color::Cyan)),
            Text::styled(format!("{:19.1}", temp), Style::default().fg(COL_WHITE)),
            Text::styled(" °C\n", Style::default().fg(Color::LightGreen)),
        ]);
        lines += 1;
    }

    if let Some(mem) = &sys_info.mem {
        station_info.extend_from_slice(&[
            Text::styled("Mem          ", Style::default().fg(Color::Cyan)),
            Text::styled(
                format!(
                    "{:19.1}",
                    100.0 - (mem.free.as_u64() as f32 / mem.total.as_u64() as f32) * 100.0
                ),
                Style::default().fg(COL_WHITE),
            ),
            Text::styled(" %\n", Style::default().fg(Color::LightGreen)),
        ]);
        lines += 1;
    }

    let area = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(lines), Constraint::Min(0)].as_ref())
        .split(rect);

    Paragraph::new(station_info.iter())
        .alignment(Alignment::Left)
        .block(
            Block::default()
                .borders(Borders::RIGHT)
                .border_style(Style::default().fg(COL_DARK_CYAN)),
        )
        .render(t, area[0]);

    area[1]
}

fn render_next_job_view<T: Backend>(
    t: &mut Frame<T>,
    rect: Rect,
    station: &Station,
    vessel_name: &str,
) -> Rect {
    let mut jobs_rev = station.jobs.iter();
    let mut job_info = vec![];

    let lines = if let Some(job) = jobs_rev.next() {
        let delta_t = Utc::now() - job.start();
        let time_style = if delta_t >= chrono::Duration::zero() {
            Style::default().fg(Color::Green)
        } else {
            Style::default().fg(Color::DarkGray)
        };

        job_info.extend_from_slice(&[
            Text::styled("Next Job", Style::default().fg(Color::Yellow)),
            Text::styled(
                format!(
                    "                {:+4}'{:2}\"\n\n",
                    if delta_t.num_minutes() == 0 && delta_t < chrono::Duration::zero() {
                        -0.0
                    } else {
                        delta_t.num_minutes() as f64
                    },
                    (delta_t.num_seconds() % 60).abs()
                ),
                time_style,
            ),
            Text::styled("ID           ", Style::default().fg(Color::Cyan)),
            Text::styled(
                format!("{:>19}\n", job.id()),
                Style::default().fg(COL_WHITE),
            ),
            Text::styled("Vessel       ", Style::default().fg(Color::Cyan)),
            Text::styled(
                format!("{:>19}\n", vessel_name),
                Style::default().fg(COL_WHITE),
            ),
            Text::styled("Start        ", Style::default().fg(Color::Cyan)),
            Text::styled(
                format!("{:>19}\n", job.start().format("%Y-%m-%d %H:%M:%S")),
                Style::default().fg(COL_WHITE),
            ),
            Text::styled("End          ", Style::default().fg(Color::Cyan)),
            Text::styled(
                format!("{:>19}\n", job.end().format("%Y-%m-%d %H:%M:%S")),
                Style::default().fg(COL_WHITE),
            ),
            Text::styled("Mode         ", Style::default().fg(Color::Cyan)),
            Text::styled(
                format!("{:>19}\n", job.mode()),
                Style::default().fg(COL_WHITE),
            ),
            Text::styled("Frequency    ", Style::default().fg(Color::Cyan)),
            Text::styled(
                format!("{:19.3}", job.frequency_mhz()),
                Style::default().fg(COL_WHITE),
            ),
            Text::styled(" MHz\n\n", Style::default().fg(Color::LightGreen)),
            Text::styled("Rise         ", Style::default().fg(Color::Cyan)),
            Text::styled(
                job.observation.as_ref().map(|obs| format!("{:19.3}", obs.rise_azimuth)).unwrap_or_else(|| format!("{:>19}", "pending")),
                Style::default().fg(COL_WHITE),
            ),
            Text::styled(" °\n", Style::default().fg(Color::LightGreen)),
            Text::styled("Max          ", Style::default().fg(Color::Cyan)),
            Text::styled(
                job.observation.as_ref().map(|obs| format!("{:19.3}", obs.max_altitude)).unwrap_or_else(|| format!("{:>19}", "pending")),
                Style::default().fg(COL_WHITE),
            ),
            Text::styled(" °\n", Style::default().fg(Color::LightGreen)),
            Text::styled("Set          ", Style::default().fg(Color::Cyan)),
            Text::styled(
                job.observation.as_ref().map(|obs| format!("{:19.3}", obs.set_azimuth)).unwrap_or_else(|| format!("{:>19}", "pending")),
                Style::default().fg(COL_WHITE),
            ),
            Text::styled(" °\n", Style::default().fg(Color::LightGreen)),
        ]);

        13
    } else {
        job_info.push(Text::styled(
            "Next Job\n\n",
            Style::default().fg(Color::Yellow),
        ));
        job_info.push(Text::styled("None\n", Style::default().fg(Color::Red)));

        4
    };

    let area = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(lines), Constraint::Min(0)].as_ref())
        .split(rect);

    Paragraph::new(job_info.iter())
        .alignment(Alignment::Left)
        .block(
            Block::default()
                .borders(Borders::RIGHT)
                .border_style(Style::default().fg(COL_DARK_CYAN)),
        )
        .render(t, area[0]);

    area[1]
}

fn render_satellite_view<T: Backend>(
    t: &mut Frame<T>,
    rect: Rect,
    state: &State,
    rot_thresholds: (f64, f64),
) -> Rect {
    let mut sat_info = vec![];
    let station = state.get_active_station();
    let jobs = &station.jobs;

    sat_info.push(Text::styled(
        "Satellite\n\n",
        Style::default().fg(Color::Yellow),
    ));

    let lines = if jobs.is_empty() {
        sat_info.push(Text::styled("None\n", Style::default().fg(Color::Red)));

        4
    } else {
        let job = jobs.iter().next().unwrap();
        sat_info.extend_from_slice(&[
            Text::styled("Orbit        ", Style::default().fg(Color::Cyan)),
            Text::styled(
                format!("{:>19}", job.sat().orbit_nr),
                Style::default().fg(COL_WHITE),
            ),
            Text::styled("\n", Style::default().fg(Color::LightGreen)),
            Text::styled("Latitude     ", Style::default().fg(Color::Cyan)),
            Text::styled(
                format!("{:>19.3}", job.sat().lat_deg),
                Style::default().fg(COL_WHITE),
            ),
            Text::styled(" °\n", Style::default().fg(Color::LightGreen)),
            Text::styled("Longitude    ", Style::default().fg(Color::Cyan)),
            Text::styled(
                format!("{:>19.3}", job.sat().lon_deg),
                Style::default().fg(COL_WHITE),
            ),
            Text::styled(" °\n", Style::default().fg(Color::LightGreen)),
            Text::styled("Altitude     ", Style::default().fg(Color::Cyan)),
            Text::styled(
                format!("{:>19.3}", job.sat().alt_km),
                Style::default().fg(COL_WHITE),
            ),
            Text::styled(" km\n", Style::default().fg(Color::LightGreen)),
            Text::styled("Velocity     ", Style::default().fg(Color::Cyan)),
            Text::styled(
                format!("{:>19.3}", job.sat().vel_km_s),
                Style::default().fg(COL_WHITE),
            ),
            Text::styled(" km/s\n", Style::default().fg(Color::LightGreen)),
            Text::styled("Range        ", Style::default().fg(Color::Cyan)),
            Text::styled(
                format!("{:>19.3}", job.sat().range_km),
                Style::default().fg(COL_WHITE),
            ),
            Text::styled(" km\n", Style::default().fg(Color::LightGreen)),
            Text::styled("Range Rate   ", Style::default().fg(Color::Cyan)),
            Text::styled(
                format!("{:>19.3}", job.sat().range_rate_km_sec),
                Style::default().fg(COL_WHITE),
            ),
            Text::styled(" km/s\n", Style::default().fg(Color::LightGreen)),
        ]);

        if let Some((azimuth, elevation)) = state.rotator_position {
            let az_diff = (azimuth - job.sat().az_deg).abs();
            let el_diff = (elevation - job.sat().el_deg).abs();

            let rotator_color = match az_diff.max(el_diff) {
                delta if delta < rot_thresholds.0 => COL_WHITE,
                delta if delta < rot_thresholds.1 => Color::Yellow,
                _ => Color::Red,
            };

            sat_info.extend_from_slice(&[
                Text::styled("Azimuth     ", Style::default().fg(Color::Cyan)),
                Text::styled(
                    format!("{:>8.3}", azimuth),
                    Style::default().fg(rotator_color),
                ),
                Text::styled(" °   ", Style::default().fg(Color::LightGreen)),
                Text::styled(
                    format!("{:>7.3}", job.sat().az_deg),
                    Style::default().fg(COL_WHITE),
                ),
                Text::styled(" °\n", Style::default().fg(Color::LightGreen)),
                Text::styled("Elevation   ", Style::default().fg(Color::Cyan)),
                Text::styled(
                    format!("{:>8.3}", elevation),
                    Style::default().fg(rotator_color),
                ),
                Text::styled(" °   ", Style::default().fg(Color::LightGreen)),
                Text::styled(
                    format!("{:>7.3}", job.sat().el_deg),
                    Style::default().fg(COL_WHITE),
                ),
                Text::styled(" °\n", Style::default().fg(Color::LightGreen)),
            ]);
        } else {
            sat_info.extend_from_slice(&[
                Text::styled("Azimuth      ", Style::default().fg(Color::Cyan)),
                Text::styled(
                    format!("{:>19.3}", job.sat().az_deg),
                    Style::default().fg(COL_WHITE),
                ),
                Text::styled(" °\n", Style::default().fg(Color::LightGreen)),
                Text::styled("Elevation    ", Style::default().fg(Color::Cyan)),
                Text::styled(
                    format!("{:>19.3}", job.sat().el_deg),
                    Style::default().fg(COL_WHITE),
                ),
                Text::styled(" °\n", Style::default().fg(Color::LightGreen)),
            ]);
        }

        12
    };

    let area = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(lines), Constraint::Min(0)].as_ref())
        .split(rect);

    Paragraph::new(sat_info.iter())
        .alignment(Alignment::Left)
        .block(
            Block::default()
                .borders(Borders::RIGHT)
                .border_style(Style::default().fg(COL_DARK_CYAN)),
        )
        .render(t, area[0]);

    area[1]
}

fn render_future_jobs_view<T: Backend>(t: &mut Frame<T>, rect: Rect, station: &Station) -> Rect {
    let mut jobs_info = vec![];
    let mut lines = 4u16;

    jobs_info.push(Text::styled(
        format!("Future Jobs ({})\n\n", station.jobs.len()),
        Style::default().fg(Color::Yellow),
    ));

    let queue_status = match (station.queue_error.as_ref(), station.queue_updated) {
        (Some(_), Some(time)) => format!("Refresh failed | last {} UTC", time.format("%H:%M:%S")),
        (Some(_), None) => "Queue refresh failed".to_owned(),
        (None, None) => "Loading queue".to_owned(),
        (None, Some(time)) => format!("Updated {} UTC", time.format("%H:%M:%S")),
    };
    jobs_info.push(Text::raw(format!("{}\n", queue_status)));
    lines += 1;
    if station.details_error.is_some() {
        jobs_info.push(Text::raw("Observation details unavailable\n"));
        lines += 1;
    }
    if station.jobs.is_empty() {
        if station.queue_error.is_none() && station.queue_updated.is_some() {
            jobs_info.push(Text::raw("No jobs scheduled\n"));
        }
    } else {
        let jobs_rev = station
            .jobs
            .iter()
            .take((rect.height as usize).saturating_sub(lines as usize) / 2);

        for job in jobs_rev {
            let delta_t = Utc::now() - job.start();
            jobs_info.extend_from_slice(&[
                Text::styled(
                    format!("#{:<7}─┬", job.id()),
                    Style::default().fg(Color::Cyan),
                ),
                Text::styled(
                    format!("{:>26}", job.vessel_name()),
                    Style::default().fg(Color::Yellow),
                ),
                Text::styled("┐\n", Style::default().fg(Color::Cyan)),
                Text::styled(
                    format!(
                        "{:5}'{:2}\"",
                        delta_t.num_minutes(),
                        (delta_t.num_seconds() % 60).abs()
                    ),
                    Style::default().fg(Color::DarkGray),
                ),
                Text::styled("└", Style::default().fg(Color::Cyan)),
                Text::styled(
                    format!("{:>10} ", job.mode()),
                    Style::default().fg(COL_WHITE),
                ),
                Text::styled(
                    format!("{:11.3}", job.frequency_mhz()),
                    Style::default().fg(COL_WHITE),
                ),
                Text::styled(" MHz", Style::default().fg(Color::LightGreen)),
                Text::styled("┘\n", Style::default().fg(Color::Cyan)),
            ]);

            lines += 2;
        }
    }

    let area = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(lines), Constraint::Min(0)].as_ref())
        .split(rect);

    Paragraph::new(jobs_info.iter())
        .alignment(Alignment::Left)
        .block(
            Block::default()
                .borders(Borders::RIGHT)
                .border_style(Style::default().fg(COL_DARK_CYAN)),
        )
        .render(t, area[0]);

    area[1]
}

fn render_recent<T: Backend>(t: &mut Frame<T>, rect: Rect, station: &Station) {
    let text = match &station.recent {
        Err(error) => format!("Observation refresh failed: {}", error),
        Ok(items) if items.is_empty() => "No recent observations loaded".to_owned(),
        Ok(items) => items.iter().map(|obs| format!(
            "{} UTC  {:<12}  {}{}{}\nhttps://network.satnogs.org/observations/{}/",
            obs.end.format("%m-%d %H:%M"),
            obs.status,
            if obs.waterfall.is_some() { "waterfall  " } else { "" },
            if obs.payload.is_some() { "audio/payload  " } else { "" },
            format_args!("{} data entries", obs.demoddata.len()),
            obs.id
        )).collect::<Vec<_>>().join("\n"),
    };
    let content = [Text::raw(text)];
    Paragraph::new(content.iter())
        .block(Block::default().title("Recent observations").borders(Borders::ALL))
        .render(t, rect);
}

fn render_panel<T: Backend>(t: &mut Frame<T>, rect: Rect, title: &str, text: &str) {
    let content = [Text::raw(text.to_owned())];
    Paragraph::new(content.iter())
        .block(Block::default().title(title).borders(Borders::ALL))
        .render(t, rect);
}

fn render_diagnostics<T: Backend>(t: &mut Frame<T>, rect: Rect, id: u64) {
    let text = crate::diagnostics::read(id);
    let content = [Text::raw(text)];
    Paragraph::new(content.iter())
        .block(Block::default().title("Station client diagnostics").borders(Borders::ALL))
        .render(t, rect);
}

fn render_log_view<T: Backend>(t: &mut Frame<T>, rect: Rect, logs: &LogQueue) {
    let block = Block::default()
        .borders(Borders::RIGHT | Borders::LEFT | Borders::TOP)
        .border_style(Style::default().fg(COL_DARK_CYAN))
        .title("Log")
        .title_style(Style::default().fg(Color::Yellow));

    let inner = block.inner(rect);
    let empty_line = (0..inner.width).map(|_| " ").collect::<String>() + "\n";

    // clear background of the log window
    Paragraph::new(
        (0..inner.height)
            .map(|_| Text::raw(&empty_line))
            .collect::<Vec<_>>()
            .iter(),
    )
    .render(t, inner);

    Paragraph::new(
        logs.iter()
            .take(9)
            .map(|(time, level, message)| {
                let style = match level {
                    log::Level::Warn => Style::default().fg(Color::Yellow),
                    log::Level::Error => Style::default().fg(Color::Red),
                    _ => Style::default(),
                };

                (
                    Text::raw(format!("{}", time)),
                    Text::styled(format!(" {:8} ", level), style),
                    Text::raw(format!("{}\n", message)),
                )
            })
            .collect::<Vec<_>>()
            .iter()
            .rev()
            .fold(Vec::new(), |mut logs, log| {
                logs.push(&log.0);
                logs.push(&log.1);
                logs.push(&log.2);
                logs
            })
            .into_iter(),
    )
    .block(block)
    .render(t, rect);
}

#[cfg(test)]
mod rf_plot_tests {
    use super::RfPlot::{Off, Spectrum, Waterfall};

    #[test]
    fn selecting_a_plot_replaces_the_previous_one_and_pressing_again_hides_it() {
        assert_eq!(Off.toggle(Waterfall), Waterfall);
        assert_eq!(Waterfall.toggle(Waterfall), Off);
        assert_eq!(Spectrum.toggle(Waterfall), Waterfall);
        assert_eq!(Waterfall.toggle(Spectrum), Spectrum);
        assert_eq!(Spectrum.toggle(Spectrum), Off);
    }
}
