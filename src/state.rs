//! `/run/sectorwrap/<key>.state`: which ublk device serves a drive path. The file outlives a crashed
//! worker, so its successor finds the device to take over; it disappears with the device.

use std::fs;
use std::io;

pub const DIR: &str = "/run/sectorwrap";

#[derive(Clone, Debug, Default)]
pub struct State {
    pub key: String,
    pub dev: u32,
    pub sg: String,
    pub wwid: String,
    pub hba_port: String,
    pub pid: i32,
    pub bytes: u64,
    pub write_cache: bool,
    /// Unix times of the last takeovers after a crash.
    pub recoveries: Vec<u64>,
}

impl State {
    pub fn read(key: &str) -> Option<State> {
        let text = fs::read_to_string(file(key)).ok()?;
        let mut s = State {
            key: key.to_owned(),
            ..Default::default()
        };
        let mut dev = None;
        for line in text.lines() {
            let Some((name, value)) = line.split_once('=') else {
                continue;
            };
            match name {
                "dev" => dev = value.parse().ok(),
                "sg" => s.sg = value.to_owned(),
                "wwid" => s.wwid = value.to_owned(),
                "hba_port" => s.hba_port = value.to_owned(),
                "pid" => s.pid = value.parse().unwrap_or(0),
                "bytes" => s.bytes = value.parse().unwrap_or(0),
                "write_cache" => s.write_cache = value == "1",
                "recoveries" => {
                    s.recoveries = value.split(',').filter_map(|t| t.parse().ok()).collect()
                }
                _ => {}
            }
        }
        s.dev = dev?;
        Some(s)
    }

    pub fn all() -> Vec<State> {
        let keys: Vec<String> = fs::read_dir(DIR)
            .map(|d| {
                d.flatten()
                    .filter_map(|e| e.file_name().into_string().ok())
                    .filter_map(|n| n.strip_suffix(".state").map(str::to_owned))
                    .filter(|k| !k.starts_with('.'))
                    .collect()
            })
            .unwrap_or_default();
        let mut all: Vec<State> = keys.iter().filter_map(|k| State::read(k)).collect();
        all.sort_by_key(|s| s.dev);
        all
    }

    pub fn write(&self) -> io::Result<()> {
        fs::create_dir_all(DIR)?;
        let recoveries: Vec<String> = self.recoveries.iter().map(u64::to_string).collect();
        let text = format!(
            "dev={}\nsg={}\nwwid={}\nhba_port={}\npid={}\nbytes={}\nwrite_cache={}\nrecoveries={}\n",
            self.dev,
            self.sg,
            self.wwid,
            self.hba_port,
            self.pid,
            self.bytes,
            u8::from(self.write_cache),
            recoveries.join(",")
        );
        let tmp = format!("{DIR}/.{}.state", self.key);
        fs::write(&tmp, text)?;
        fs::rename(tmp, file(&self.key))
    }

    pub fn remove(key: &str) {
        let _ = fs::remove_file(file(key));
    }

    pub fn block_device(&self) -> String {
        format!("/dev/ublkb{}", self.dev)
    }
}

fn file(key: &str) -> String {
    format!("{DIR}/{key}.state")
}
