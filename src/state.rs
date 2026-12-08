//! `/run/sectorwrap/<wwid>.state`: which ublk device serves a drive, and over which paths. The
//! file outlives a crashed worker, so its successor finds the device to take over; it
//! disappears with the device.

use std::fs;
use std::io;

pub const DIR: &str = "/run/sectorwrap";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PathState {
    pub id: String,
    pub sg: String,
    pub hba_port: String,
    pub up: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    /// The drive's WWID.
    pub key: String,
    pub dev: u32,
    /// The systemd unit the worker runs as (`sectorwrap@<instance>.service`).
    pub unit: String,
    pub pid: i32,
    pub bytes: u64,
    pub write_cache: bool,
    /// Unix times of the last takeovers after a crash.
    pub recoveries: Vec<u64>,
    pub paths: Vec<PathState>,
}

impl State {
    pub fn read(key: &str) -> Option<State> {
        State::parse(key, &fs::read_to_string(file(key)).ok()?)
    }

    fn parse(key: &str, text: &str) -> Option<State> {
        let mut s = State {
            key: key.to_owned(),
            ..Default::default()
        };
        let mut dev = None;
        let (mut sg, mut hba_port) = (String::new(), String::new());
        for line in text.lines() {
            let Some((name, value)) = line.split_once('=') else {
                continue;
            };
            match name {
                "dev" => dev = value.parse().ok(),
                "unit" => s.unit = value.to_owned(),
                "pid" => s.pid = value.parse().unwrap_or(0),
                "bytes" => s.bytes = value.parse().unwrap_or(0),
                "write_cache" => s.write_cache = value == "1",
                "recoveries" => {
                    s.recoveries = value.split(',').filter_map(|t| t.parse().ok()).collect()
                }
                "path" => {
                    let f: Vec<&str> = value.split(' ').collect();
                    if let [id, sg, hba_port, state] = f[..] {
                        s.paths.push(PathState {
                            id: id.to_owned(),
                            sg: sg.to_owned(),
                            hba_port: hba_port.trim_matches('-').to_owned(),
                            up: state == "up",
                        });
                    }
                }
                // written by sectorwrap 0.1 (one path per drive, keyed by path)
                "sg" => sg = value.to_owned(),
                "hba_port" => hba_port = value.to_owned(),
                _ => {}
            }
        }
        if s.paths.is_empty() && !sg.is_empty() {
            s.paths.push(PathState {
                id: key.to_owned(),
                sg,
                hba_port,
                up: true,
            });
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

    fn text(&self) -> String {
        let recoveries: Vec<String> = self.recoveries.iter().map(u64::to_string).collect();
        let mut text = format!(
            "dev={}\nunit={}\npid={}\nbytes={}\nwrite_cache={}\nrecoveries={}\n",
            self.dev,
            self.unit,
            self.pid,
            self.bytes,
            u8::from(self.write_cache),
            recoveries.join(",")
        );
        for p in &self.paths {
            let hba_port = if p.hba_port.is_empty() {
                "-"
            } else {
                &p.hba_port
            };
            let state = if p.up { "up" } else { "down" };
            text += &format!("path={} {} {hba_port} {state}\n", p.id, p.sg);
        }
        text
    }

    pub fn write(&self) -> io::Result<()> {
        fs::create_dir_all(DIR)?;
        let tmp = format!("{DIR}/.{}.state", self.key);
        fs::write(&tmp, self.text())?;
        fs::rename(tmp, file(&self.key))
    }

    pub fn remove(key: &str) {
        let _ = fs::remove_file(file(key));
    }

    pub fn block_device(&self) -> String {
        format!("/dev/ublkb{}", self.dev)
    }

    /// `sg3 6:0 up, sg8 6:1 down`
    pub fn paths_text(&self) -> String {
        let all: Vec<String> = self
            .paths
            .iter()
            .map(|p| {
                let state = if p.up { "up" } else { "down" };
                let sg = p.sg.trim_start_matches("/dev/");
                if p.hba_port.is_empty() {
                    format!("{sg} {state}")
                } else {
                    format!("{sg} {} {state}", p.hba_port)
                }
            })
            .collect();
        all.join(", ")
    }
}

fn file(key: &str) -> String {
    format!("{DIR}/{key}.state")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let s = State {
            key: "naa.5000c500bb3502bc".into(),
            dev: 3,
            unit: "sectorwrap@naa.5000c500bb3502bc.service".into(),
            pid: 4711,
            bytes: 1_551_826_726_912,
            write_cache: false,
            recoveries: vec![1, 2],
            paths: vec![
                PathState {
                    id: "0x5000c500bb3502be".into(),
                    sg: "/dev/sg3".into(),
                    hba_port: "6:0".into(),
                    up: true,
                },
                PathState {
                    id: "7:0:0:0".into(),
                    sg: "/dev/sg9".into(),
                    hba_port: String::new(),
                    up: false,
                },
            ],
        };
        assert_eq!(State::parse(&s.key, &s.text()), Some(s.clone()));
        assert_eq!(s.paths_text(), "sg3 6:0 up, sg9 down");
    }

    #[test]
    fn version_0_1() {
        let text = "dev=1\nsg=/dev/sg4\nwwid=naa.5000c500bb34cb34\nhba_port=6:0\npid=9\n\
                    bytes=5\nwrite_cache=0\nrecoveries=\n";
        let s = State::parse("0x5000c500bb34cb36", text).unwrap();
        assert_eq!(s.dev, 1);
        assert_eq!(s.paths.len(), 1);
        assert_eq!(s.paths[0].sg, "/dev/sg4");
        assert!(s.paths[0].up);
    }
}
