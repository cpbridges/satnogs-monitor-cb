use std::io::Read;

pub fn read(station_id: u64) -> String {
    let root = std::env::var("SATNOGS_DIAGNOSTICS_DIR")
        .unwrap_or_else(|_| "/diagnostics".to_owned());
    let path = std::path::Path::new(&root).join(format!("{}.txt", station_id));
    match std::fs::File::open(path) {
        Ok(file) => {
            let stale = file.metadata().ok().and_then(|metadata| metadata.modified().ok())
                .and_then(|time| time.elapsed().ok()).is_none_or(|age| age.as_secs() > 90);
            let mut text = String::new();
            if file.take(4096).read_to_string(&mut text).is_err() {
                return "Diagnostics snapshot unreadable".to_owned();
            }
            let clean: String = text.chars()
                .filter(|ch| *ch == '\n' || !ch.is_control()).collect();
            if stale { format!("STALE snapshot\n{}", clean) } else { clean }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            "No station-side diagnostics feed mounted".to_owned()
        }
        Err(error) => format!("Diagnostics unavailable: {}", error),
    }
}
