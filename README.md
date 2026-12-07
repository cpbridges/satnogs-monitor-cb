# SatNOGS Monitor CB

A terminal dashboard for operating my local SatNOGS ground station, **M0KSF (2433)**. I forked [wose/satnogs-monitor](https://github.com/wose/satnogs-monitor) so I could use one screen on my Mac to see whether the station is checking in, what it is scheduled to receive, what is happening during the pass, and which results reach SatNOGS Network.

The monitor can run against the public Network API alone. For my local station, an optional read-only SSH relay adds client diagnostics, rotator measurements when available, and the live RF waterfall stream.

## Screenshots

<!-- Add screenshots as PNGs under docs/screenshots/, then uncomment or add these images.

### Station dashboard and scheduled satellite footprints
![Station dashboard showing scheduled satellites, the job queue and pass status](docs/screenshots/station-dashboard.png)

### Live spectrum and pointing
![Live spectrum with expected signal marker, peak-to-noise-floor measurements and pointing](docs/screenshots/live-spectrum.png)

### Waterfall and recent observations
![Waterfall view and observation results](docs/screenshots/waterfall-and-results.png)

-->

## What's changed

- **Station health.** Connectivity, scheduling availability, testing mode, and last check-in are shown separately. Health refreshes every 30 seconds. A connected station can be unavailable for general scheduling and still receive its queued jobs.
- **Queue and pass state.** The queue loads from the Network jobs endpoint, with observation details filled in separately. The monitor distinguishes an empty queue from a failed refresh and keeps the last successful queue visible on failure. The pass panel combines Network scheduling with available evidence of client job receipt, reception, and upload. Missing station evidence is shown as unavailable.
- **All scheduled satellites on the map.** One position marker per distinct satellite, with matching colours for its ground track and geometric horizon footprint. Cycle all, selected, or no footprints independently of the ground-track toggle.
- **Live RF and pointing.** Switch between spectrum, waterfall, and both plots hidden. The spectrum shows frequency in MHz from the waterfall header, an expected-signal marker when pass metadata is available, and a held trace after reception ends. The pass panel shows FFT bin width, row rate and gaps, sample age, and live Hamlib azimuth and elevation when available. Pointing error is relative to the predicted target.
- **Observation results.** Browse the latest ten ended Network observations, with status, links, waterfall and audio/payload availability, and counts of demodulated data entries. The client panel shows per-observation pending files and available upload evidence from the station.
- **Local recording.** Save and replay the terminal session with asciinema. The SSH relay can follow scheduled observations, recover a pass already in progress, and archive completed waterfall streams. When a signal window is available, the monitor logs peak power, noise floor, and their difference to a per-observation CSV.

## Quick start

Requires Docker, the pinned submodule checked out, and a terminal at least **115 columns × 32 rows**. The example build targets Apple Silicon. The public view uses no station SSH connection.

```sh
git clone --recurse-submodules https://github.com/cpbridges/satnogs-monitor-cb.git
cd satnogs-monitor-cb
docker build --platform linux/arm64 -t satnogs-monitor-cb .
docker run --rm -it satnogs-monitor-cb --station 2433
```

Replace `2433` with the Network station ID you want to monitor. The public view shows station health, the map, the queue, and recent results. RF samples and station-side measurements require a live feed.

## Connect my local station

The example below uses the same architecture as the station 2433 deployment. Docker runs the UI on the Mac. The relay runs on the Mac and uses an existing authenticated SSH control connection to read the Linux station. The SSH account needs read access to the client output directory and relevant systemd journal. The optional Hamlib measurement uses the read-only position query on station localhost port `4533`.

Set the SSH target, systemd unit, and client output path for your installation. Both modes accept a Network station ID. Use the same ID for the relay and monitor. Keep your actual values in your shell or in an ignored local configuration file.

```sh
station_id=2433
station_ssh='operator@station-host'
station_unit='satnogs-client.service'
station_output='/tmp/.satnogs/data'
socket="$HOME/.ssh/satnogs-monitor-control"

# Establish an authenticated control connection, or reuse it if it is open.
ssh -S "$socket" -O check "$station_ssh" ||
  ssh -MNf -S "$socket" "$station_ssh"

mkdir -p live/diagnostics live/recordings
container="satnogs-monitor-$station_id"
docker run --rm -dit --name "$container" \
  --mount "type=bind,source=$PWD/live/diagnostics,target=/diagnostics,readonly" \
  --mount "type=bind,source=$PWD/live/recordings,target=/recordings" \
  -e SATNOGS_SNR_DIR=/recordings \
  --entrypoint /bin/sh satnogs-monitor-cb \
  -c 'mkdir -p /station-stream; stty rows 40 cols 130; exec satnogs-monitor --station "$1" --spectrum --data-path /station-stream' monitor "$station_id"

python3 -u tools/station-relay.py "$station_ssh" \
  --socket "$socket" --unit "$station_unit" --data-path "$station_output" \
  --station "$station_id" --state-dir live --container "$container" --follow
```

Leave the relay running and open a second terminal with `docker attach satnogs-monitor-2433`. Detach with **Ctrl-P**, then **Ctrl-Q** to leave it running. The relay takes a station-specific lock in its local state directory. Use a separate state directory for each independent setup. The relay updates the local diagnostics snapshot and writes incoming waterfall bytes inside the container so the monitor sees file events on Docker Desktop. It does not write to the station. A diagnostics snapshot older than 90 seconds is marked stale.

## Controls and configuration

| Key | Action |
| --- | --- |
| `s` | Switch to spectrum. Press it again to hide the plot. |
| `w` | Switch to waterfall. Press it again to hide the plot. |
| `g` | Toggle ground tracks. Satellite markers stay visible. |
| `f` | Cycle all, off, and selected-satellite footprints. |
| `[` / `]` | Select the previous or next satellite on the map. |
| `o` / `d` | Open recent Network results or station client diagnostics in the side panel. |
| `r` | Refresh station health, jobs, and observation results. |
| `+` / `-` | Adjust spectrum zoom. |
| `l` / `Ctrl-L` | Toggle logs or force a full redraw. |
| `Tab` / `q` | Switch configured station or quit. |

| Monitor option | Effect |
| --- | --- |
| `-s, --station ID` | Monitor a Network station. |
| `-l, --local ID` | Enable local-station monitoring on the host running the monitor. |
| `--data-path PATH` | Watch a directory for in-progress waterfall files. |
| `--spectrum` / `--waterfall` | Choose the startup plot. These options are mutually exclusive. A data path defaults to spectrum unless another mode is set. |
| `--no-spectrum` | Suppress spectrum at startup. With default settings, both plots start hidden. |
| `--orbits NUM` | Number of orbits to draw for each ground track. Default 3. |
| `--db-min DB`, `--db-max DB` | Set plot power bounds. |
| `--waterfall-zoom FACTOR` | Set initial spectrum zoom, from 1 to 10. |
| `--job-update-interval SECONDS` | Override the 600-second automatic job refresh. |
| `--rotctld-address IP:PORT`, `--rotctld-interval INTERVAL` | Configure a direct Hamlib read connection and polling interval. |

The relay takes `--station`, `--container`, and `--state-dir` (default `live`). Use `--rotctld-port 0` to skip the station-local Hamlib poll, or set the client’s port. It accepts `--follow` or `--observation ID --until ISO_TIMESTAMP` for one pass. `SATNOGS_DIAGNOSTICS_DIR` overrides the monitor's default diagnostics directory, `/diagnostics`. `SATNOGS_SNR_DIR` enables CSV logging to a writable local directory. Set `SATNOGS_DOPPLER_MODE=corrected` in the container when the receiver compensates for Doppler. Otherwise the expected signal uses the predicted uncorrected sky frequency.

### Interpreting the RF measurements

The logger records the strongest finite FFT bin within **±5 kHz** of the expected signal and estimates the noise floor from the median of bins outside a **±10 kHz** guard. Their difference is a peak-bin-to-noise-floor estimate in dB. Use the receiver's actual Doppler mode when interpreting it. Footprints are instantaneous geometric horizon contours computed from each satellite's propagated position and altitude. They describe line of sight.

## Record and replay

```sh
asciinema rec -c 'docker attach satnogs-monitor-2433' live/recordings/pass.cast
asciinema play live/recordings/pass.cast
```

Press **Ctrl-L** after attaching to capture a full redraw. Detach with **Ctrl-P**, then **Ctrl-Q** to finish recording. The recording stays local. The relay saves completed raw streams as `live/recordings/waterfall-<id>.dat`. With CSV logging enabled, the monitor writes `live/recordings/snr-<id>.csv` alongside them.

## Upstream and license

This fork builds on [SatNOGS Monitor](https://github.com/wose/satnogs-monitor), including its SatNOGS Network API compatibility fixes. See the upstream project for its terminal UI and orbital prediction foundations, and the [SatNOGS Monitor wiki](https://wiki.satnogs.org/SatNOGS_Monitor) for background. Distributed under the upstream [GPL-3.0 license](LICENSE).

## Before committing

Install [Gitleaks](https://github.com/gitleaks/gitleaks) and ensure Python 3 is
available. Enable the repository's local checks after cloning:

```sh
git config --local core.hooksPath .githooks
.githooks/pre-commit
```

The hook checks the staged files for private-key markers, local station files,
recordings, and files larger than 5 MiB, then scans staged changes with Gitleaks.
Keep actual SSH details, station configuration, and captured pass data outside
the public commit. Review screenshots before staging them.
