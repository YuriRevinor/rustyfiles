//! Bandizip Fast Drag and Drop waits for the destination before extracting the selected files.
//! Its shell extension normally answers during the drop. We have only the paths at that point,
//! so answer the v1 request directly, without loading a shell extension on the UI thread.

use std::cell::Cell;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, Instant};
use windows::core::{Owned, w};
use windows::Win32::Foundation::{WAIT_ABANDONED, WAIT_OBJECT_0};
use windows::Win32::System::Memory::{FILE_MAP_WRITE, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile};
use windows::Win32::System::Threading::{MUTEX_MODIFY_STATE, OpenMutexW, ReleaseMutex, SYNCHRONIZATION_SYNCHRONIZE, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::{GetClassNameW, GetForegroundWindow};

thread_local! {
    static SUBMIT: Cell<Option<Instant>> = const { Cell::new(None) };
}

fn foreground() -> bool {
    let mut class = [0u16; 64];
    let n = unsafe { GetClassNameW(GetForegroundWindow(), &mut class) };
    class[..n as usize].iter().copied().eq("BandizipClass".encode_utf16())
}

// GPUI activates our window on Submit. Its drop keeper still sees the source just before that.
pub(crate) fn note_drop(empty: bool) {
    SUBMIT.set((empty && !super::our_drag_running() && foreground()).then(Instant::now));
}

fn current(time: Option<Instant>) -> bool {
    time.is_some_and(|start| start.elapsed() < Duration::from_secs(1))
}

pub fn directory_target() -> bool {
    current(SUBMIT.get()) || foreground()
}

fn destination(dir: &Path) -> Option<[u16; 260]> {
    if !dir.is_absolute() {
        return None;
    }
    let mut path = [0; 260];
    for (i, unit) in dir.as_os_str().encode_wide().enumerate() {
        if i == path.len() - 1 || unit == 0 {
            return None;
        }
        path[i] = unit;
    }
    Some(path)
}

// The mapping is 525 bytes: version, state, then a NUL-terminated UTF-16 path.
// Bandizip resets only the state byte back to 1 after consuming a drop, leaving the previous path behind.
// Only claim a pending v1 request, and publish the ready flag last.
// SAFETY: the caller holds the mutex and a writable, aligned view of at least 525 bytes.
unsafe fn reply(view: *mut u8, path: &[u16; 260]) {
    unsafe {
        if view.read_volatile() == 1 && view.add(1).read_volatile() == 1 {
            std::ptr::copy_nonoverlapping(path.as_ptr(), view.add(2).cast::<u16>(), path.len());
            view.add(1).write_volatile(2);
        }
    }
}

pub fn finish_drop(dir: &Path) {
    if !current(SUBMIT.take()) {
        return;
    }
    let Some(path) = destination(dir) else { return };
    // The source consumes the result as soon as Drop returns. Never wait for a busy sender.
    unsafe {
        let Ok(lock) = OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE | MUTEX_MODIFY_STATE, false, w!("BandizipDragDropExtMutex")) else { return };
        let lock = Owned::new(lock);
        let Ok(mapping) = OpenFileMappingW(FILE_MAP_WRITE.0, false, w!("BandizipDragDropExtMapping")) else { return };
        let mapping = Owned::new(mapping);
        match WaitForSingleObject(*lock, 0) {
            WAIT_OBJECT_0 => {
                let view = MapViewOfFile(*mapping, FILE_MAP_WRITE, 0, 0, 525);
                if !view.Value.is_null() {
                    reply(view.Value.cast(), &path);
                    let _ = UnmapViewOfFile(view);
                }
            }
            WAIT_ABANDONED => {}
            _ => return,
        }
        let _ = ReleaseMutex(*lock);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bandizip_path_must_fit_including_the_terminator() {
        let dir = format!("C:\\{}", "a".repeat(256));
        assert_eq!(destination(Path::new(&dir)).unwrap()[259], 0);
        assert!(destination(Path::new(&(dir + "b"))).is_none());
        assert!(destination(Path::new("relative")).is_none());
        assert!(destination(Path::new("C:\\bad\0name")).is_none());
    }

    #[test]
    fn bandizip_only_answers_pending_v1_requests() {
        let first_path = destination(Path::new(r"C:\子目录 A\更长的路径")).unwrap();
        let second_path = destination(Path::new(r"C:\短")).unwrap();
        let mut data = [0u16; 263];
        for header in [[0, 1], [2, 1], [1, 0], [1, 2]] {
            data[0] = u16::from_le_bytes(header);
            let before = data;
            unsafe { reply(data.as_mut_ptr().cast(), &first_path) };
            assert_eq!(data, before);
        }
        data[0] = u16::from_le_bytes([1, 1]);
        data[261] = 42;
        unsafe { reply(data.as_mut_ptr().cast(), &first_path) };
        assert_eq!(data[0].to_le_bytes(), [1, 2]);
        assert_eq!(&data[1..261], &first_path);
        assert_eq!(data[261], 42);

        // Bandizip resets only the state byte back to 1 between drops from the same window.
        data[0] = u16::from_le_bytes([1, 1]);
        unsafe { reply(data.as_mut_ptr().cast(), &second_path) };
        assert_eq!(data[0].to_le_bytes(), [1, 2]);
        assert_eq!(&data[1..261], &second_path);
        assert_eq!(data[261], 42);
    }

    #[test]
    fn bandizip_ignores_stale_and_nonempty_drops() {
        assert!(!current(None));
        assert!(!current(Some(Instant::now() - Duration::from_secs(2))));
        SUBMIT.set(Some(Instant::now()));
        note_drop(false);
        assert!(SUBMIT.get().is_none());
    }
}
