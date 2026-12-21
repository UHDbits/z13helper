//! Kernel notification of new hidraw nodes, so relighting a re-attached
//! keyboard needs no periodic scan.

use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// inotify watch on the directory that holds hidraw nodes.
pub struct HidrawWatch(File);

impl HidrawWatch {
    pub fn new(directory: &Path) -> io::Result<Self> {
        let directory = CString::new(directory.as_os_str().as_bytes())?;
        // SAFETY: inotify_init1 takes no pointers and returns a new descriptor.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` was just created and nothing else owns it.
        let file = unsafe { File::from_raw_fd(fd) };
        // SAFETY: `directory` is a valid NUL-terminated path for the call.
        if unsafe { libc::inotify_add_watch(fd, directory.as_ptr(), libc::IN_CREATE) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(file))
    }

    /// Consume pending events; whether any of them created a hidraw node.
    pub fn node_created(&self) -> bool {
        // Fits any single event: the kernel only returns whole ones.
        let mut events = [0_u8; 4096];
        let mut created = false;
        while let Ok(count @ 1..) = (&self.0).read(&mut events) {
            // Only file names can spell this; the header fields are integers.
            created |= events[..count].windows(6).any(|name| name == b"hidraw");
        }
        created
    }
}

impl AsRawFd for HidrawWatch {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{Duration, Instant};

    #[test]
    fn reports_only_new_hidraw_nodes_once() {
        let root = std::env::temp_dir().join(format!("z13-hotplug-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("hidraw0"), []).unwrap();
        let watch = HidrawWatch::new(&root).unwrap();
        assert!(!watch.node_created());

        fs::write(root.join("ttyACM0"), []).unwrap();
        assert!(!watch.node_created());

        fs::write(root.join("hidraw1"), []).unwrap();
        let mut fds = [crate::wake::readable(&watch)];
        crate::wake::poll(&mut fds, Some(Instant::now() + Duration::from_secs(5)));
        assert_ne!(fds[0].revents, 0);
        assert!(watch.node_created());
        assert!(!watch.node_created());

        fs::remove_dir_all(&root).unwrap();
        assert!(HidrawWatch::new(&root).is_err());
    }
}
