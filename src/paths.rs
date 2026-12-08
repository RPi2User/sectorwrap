//! The paths of one drive, shared by the worker and its queue threads.
//!
//! The worker finds paths, checks them and brings them up; a queue takes a path down when a
//! command fails because of it. A path keeps its slot when it comes back, possibly as another
//! `/dev/sgN`; every time the worker brings a path up its generation grows, and the queues open
//! the path's descriptors anew.
//!
//! The worker keeps one descriptor of every path it brought up open (its anchor) and has
//! checked the drive's identity through it. While a descriptor of a generic device is open, the
//! kernel does not give its number to another device, so a queue that opens the path by name
//! reaches the same drive as long as the generation it read is still current.

use crate::log;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
use std::sync::Mutex;

pub const MAX_PATHS: usize = 4;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PathInfo {
    /// Drive port SAS address or SCSI address (see `device::DrivePath::id`).
    pub id: String,
    pub sg: String,
    pub hba_port: String,
}

pub struct Paths {
    name: String,
    info: Mutex<Vec<PathInfo>>,
    up: [AtomicBool; MAX_PATHS],
    generation: [AtomicU32; MAX_PATHS],
    /// One eventfd per queue, signalled when a path comes up.
    wake: Vec<OwnedFd>,
}

impl Paths {
    pub fn new(name: &str, queues: usize) -> io::Result<Paths> {
        let wake = (0..queues)
            .map(|_| {
                // SAFETY: creates a new descriptor, owned below.
                let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
                if fd < 0 {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: `fd` is a fresh descriptor nobody else owns.
                Ok(unsafe { OwnedFd::from_raw_fd(fd) })
            })
            .collect::<io::Result<Vec<_>>>()?;
        Ok(Paths {
            name: name.to_owned(),
            info: Mutex::new(Vec::new()),
            up: Default::default(),
            generation: Default::default(),
            wake,
        })
    }

    /// Number of slots in use; slots `0..count()` exist.
    pub fn count(&self) -> usize {
        self.info.lock().unwrap().len()
    }

    pub fn is_up(&self, slot: usize) -> bool {
        self.up[slot].load(SeqCst)
    }

    pub fn generation(&self, slot: usize) -> u32 {
        self.generation[slot].load(SeqCst)
    }

    /// Generation and path of a slot, read together.
    pub fn current(&self, slot: usize) -> (u32, PathInfo) {
        let info = self.info.lock().unwrap();
        (self.generation(slot), info[slot].clone())
    }

    pub fn slot_of(&self, id: &str) -> Option<usize> {
        self.info.lock().unwrap().iter().position(|p| p.id == id)
    }

    /// Every slot with its path and whether it is up.
    pub fn all(&self) -> Vec<(PathInfo, bool)> {
        let info = self.info.lock().unwrap();
        info.iter()
            .enumerate()
            .map(|(slot, p)| (p.clone(), self.is_up(slot)))
            .collect()
    }

    pub fn up_count(&self) -> usize {
        (0..self.count()).filter(|&s| self.is_up(s)).count()
    }

    /// The eventfd queue `q` waits on.
    pub fn wake_fd(&self, q: usize) -> RawFd {
        self.wake[q].as_raw_fd()
    }

    /// Worker: put a checked path into its slot (its old one, or a new one) and bring it up.
    /// Returns the slot, or `None` if every slot is taken by other paths.
    pub fn bring_up(&self, path: PathInfo) -> Option<usize> {
        let mut info = self.info.lock().unwrap();
        let slot = match info.iter().position(|p| p.id == path.id) {
            Some(slot) => slot,
            None if info.len() < MAX_PATHS => {
                info.push(PathInfo::default());
                info.len() - 1
            }
            None => return None,
        };
        info[slot] = path;
        self.generation[slot].fetch_add(1, SeqCst);
        self.up[slot].store(true, SeqCst);
        drop(info);
        for fd in &self.wake {
            let one = 1u64;
            // SAFETY: writes 8 bytes from a local to an eventfd.
            unsafe { libc::write(fd.as_raw_fd(), (&one as *const u64).cast(), 8) };
        }
        Some(slot)
    }

    /// Take a path down because a command of `generation` failed on it. A failure seen on an
    /// older generation does not take down the path that has come back since. Returns whether
    /// this call took it down.
    pub fn take_down(&self, slot: usize, generation: u32, reason: &str) -> bool {
        if self.generation(slot) != generation || !self.up[slot].swap(false, SeqCst) {
            return false;
        }
        let (_, p) = self.current(slot);
        let left = self.up_count();
        log(
            if left == 0 { 3 } else { 4 },
            &format!(
                "{}: path {} ({}{}) failed, {left} path{} left: {reason}",
                self.name,
                p.id,
                p.sg,
                if p.hba_port.is_empty() {
                    String::new()
                } else {
                    format!(", HBA port {}", p.hba_port)
                },
                if left == 1 { "" } else { "s" }
            ),
        );
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(id: &str, sg: &str) -> PathInfo {
        PathInfo {
            id: id.into(),
            sg: sg.into(),
            hba_port: String::new(),
        }
    }

    #[test]
    fn slots_and_generations() {
        let p = Paths::new("test", 2).unwrap();
        assert_eq!(p.bring_up(path("a", "/dev/sg1")), Some(0));
        assert_eq!(p.bring_up(path("b", "/dev/sg2")), Some(1));
        assert_eq!((p.count(), p.up_count()), (2, 2));
        let g = p.generation(0);
        assert!(p.take_down(0, g, "test"));
        assert!(!p.take_down(0, g, "twice"));
        assert_eq!(p.up_count(), 1);
        // back as another sgN: same slot, new generation
        assert_eq!(p.bring_up(path("a", "/dev/sg7")), Some(0));
        assert_eq!(p.current(0), (g + 1, path("a", "/dev/sg7")));
        // a late failure of the old generation leaves it up
        assert!(!p.take_down(0, g, "late"));
        assert!(p.is_up(0));
        for id in ["c", "d"] {
            assert!(p.bring_up(path(id, "/dev/sg9")).is_some());
        }
        assert_eq!(p.bring_up(path("e", "/dev/sg9")), None);
    }
}
