//! Error output without Rust's global stdio lock.
//!
//! `system_server` loads several shared libraries that each carry a copy of
//! Rust's standard library with identical exported symbols. Android's dynamic
//! linker can bind one library's `std::io::stderr` path to another library's
//! statically linked implementation, and `ReentrantLock`'s numeric `ThreadId`
//! can collide across those copies. Two threads then enter `StderrLock` at
//! once and the second panics with `RefCell already borrowed`, aborting
//! `system_server`. Write to the existing stderr descriptor directly instead:
//! one bounded stack buffer and one `write(2)`, no stdio lock or `RefCell`.

use std::fmt;

const MAX_BYTES: usize = 1024;

pub(crate) fn error(args: fmt::Arguments<'_>) {
    struct Buffer {
        bytes: [u8; MAX_BYTES],
        len: usize,
    }
    impl fmt::Write for Buffer {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            let remaining = self.bytes.len().saturating_sub(self.len);
            let count = remaining.min(text.len());
            if count != 0 {
                self.bytes[self.len..self.len + count].copy_from_slice(&text.as_bytes()[..count]);
                self.len += count;
            }
            // Truncate silently; logging must never fail or panic.
            Ok(())
        }
    }

    let mut buffer = Buffer {
        bytes: [0; MAX_BYTES],
        len: 0,
    };
    let _ = fmt::write(&mut buffer, args);
    if buffer.len == 0 {
        return;
    }
    if buffer.len < buffer.bytes.len() {
        buffer.bytes[buffer.len] = b'\n';
        buffer.len += 1;
    }
    let mut offset = 0;
    while offset < buffer.len {
        // SAFETY: the slice points into a live stack buffer and the length is
        // bounded by MAX_BYTES; fd 2 is the process's existing stderr.
        let written = unsafe {
            libc::write(
                2,
                buffer.bytes[offset..].as_ptr().cast(),
                buffer.len - offset,
            )
        };
        if written > 0 {
            offset += usize::try_from(written).unwrap_or(buffer.len - offset);
        } else if written < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
        {
            continue;
        } else {
            break;
        }
    }
}
