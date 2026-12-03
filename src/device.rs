//! Finding drives: sysfs knows every SCSI generic device, its logical unit (WWID) and, on SAS,
//! the address of the target port it is reached through.

use std::fs;
use std::path::Path;

/// One path to a SCSI disk.
#[derive(Clone, Debug)]
pub struct DrivePath {
    /// `/dev/sgN`
    pub sg: String,
    /// Identity of the logical unit, the same on every path (`naa.5000c500bb3502bc`).
    pub wwid: String,
    /// SAS address of the drive port this path ends at (`0x5000c500bb3502be`), if SAS.
    pub port: Option<String>,
    /// HBA port the path leaves the host through (`6:2`), if SAS.
    pub hba_port: Option<String>,
}

impl DrivePath {
    /// Stable name of this path: the drive port's SAS address, else the WWID. It survives
    /// reboots (unlike `sgN`) and names the systemd unit `sectorwrap@<key>.service`.
    pub fn key(&self) -> &str {
        self.port.as_deref().unwrap_or(&self.wwid)
    }
}

fn read(path: &Path) -> Option<String> {
    Some(fs::read_to_string(path).ok()?.trim().to_owned())
}

fn path_of(name: &str) -> Option<DrivePath> {
    let dev = Path::new("/sys/class/scsi_generic")
        .join(name)
        .join("device");
    if read(&dev.join("type"))? != "0" {
        return None; // not a direct-access disk
    }
    let wwid = read(&dev.join("wwid"))?;
    let target = fs::canonicalize(&dev).ok()?;
    let hba_port = target.iter().find_map(|c| {
        let c = c.to_str()?;
        c.strip_prefix("port-")
            .filter(|p| p.matches(':').count() == 1)
            .map(str::to_owned)
    });
    Some(DrivePath {
        sg: format!("/dev/{name}"),
        wwid,
        port: read(&dev.join("sas_address")),
        hba_port,
    })
}

/// Every path to a SCSI disk, ordered by sg number.
pub fn all() -> Vec<DrivePath> {
    let mut names: Vec<String> = fs::read_dir("/sys/class/scsi_generic")
        .map(|d| {
            d.flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default();
    names.sort_by_key(|n| {
        n.trim_start_matches("sg")
            .parse::<u32>()
            .unwrap_or(u32::MAX)
    });
    names.iter().filter_map(|n| path_of(n)).collect()
}

/// Find the path a user means: `/dev/sgN`, `/dev/sdX`, a `/dev/disk/by-*` link, a drive port
/// address (`0x5000…`, one path) or a WWID (`naa.…`, the first path found).
pub fn resolve(spec: &str) -> Result<DrivePath, String> {
    if spec.starts_with('/') {
        let real = fs::canonicalize(spec).map_err(|e| format!("{spec}: {e}"))?;
        let name = real
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_owned();
        let sg = if name.starts_with("sg") {
            name
        } else {
            // a block device of the sd driver: find its generic device
            fs::read_dir(format!("/sys/class/block/{name}/device/scsi_generic"))
                .ok()
                .and_then(|mut d| d.next())
                .and_then(|e| e.ok()?.file_name().into_string().ok())
                .ok_or(format!("{spec} is not a SCSI disk"))?
        };
        return path_of(&sg).ok_or(format!("{spec} is not a SCSI disk with a WWID"));
    }
    all()
        .into_iter()
        .find(|p| p.port.as_deref() == Some(spec))
        .or_else(|| all().into_iter().find(|p| p.wwid == spec))
        .ok_or(format!("no drive or drive port {spec} found"))
}
