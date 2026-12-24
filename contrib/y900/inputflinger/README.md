# `DroidloomInput` stderr-lock crash fix

`system_server` on Y900 (DroidLoom 0.1.0-67, Android 17) aborted on
2026-12-24 17:24:18 while the `DroidloomInput` thread was logging from
`droidloom_window_policy::input_ffi::listen`:

```text
DroidloomInput (tid 613) SIGABRT, RefCell already borrowed
std::io::stdio::StderrLock::write_all
droidloom_window_policy::input_ffi::listen::{closure#0}
```

## Root cause

`system_server` loads `libinputflinger.so` and its `DT_NEEDED` dependency
`libinput.so`. Both are C++/Rust ELF libraries that statically link the AOSP
Rust 1.93.1 standard library and export the same default-visible Rust std
symbols (`std::io::stdio::stderr::INSTANCE`, `StderrLock::write_all`,
`std::thread::current::id::ID`, ...). `libinput.so` also has stderr-writing
paths (including `env_filter`).

In Rust 1.93.1 `std::io::stderr()` is a `static INSTANCE:
ReentrantLock<RefCell<StderrRaw>>`, and `ReentrantLock` stores only the numeric
`ThreadId` as its owner to decide whether the current thread already holds the
lock. With two DSO copies of Rust std interposed in one process, thread IDs
can collide. A second thread then treats the lock as reentrant, skips the
mutex, enters `StderrLock::write_all`, and `RefCell::borrow_mut()` panics with
`RefCell already borrowed` while the first thread still holds the borrow. The
panic inside stdio then aborts `system_server`; DroidLoom restarts the whole
cell.

The old window-policy code used `eprintln!` in seven places
(`input_ffi.rs`, `framework_ffi.rs`, `task_ffi.rs`), which compiled to
`Stderr::write_fmt` / `__eprint@plt` calls in the shared library.

## Fix

`dc79bb7` ("Y900: avoid Rust stdio lock in window policy error paths") adds
`android/framework/droidloom-window-policy/src/logging.rs`: a bounded 1024-byte
stack buffer formatted with `fmt::write` and written directly with
`libc::write(2, ...)`, with EINTR retry and no heap allocation or Rust stdio
state. All seven `eprintln!` calls in that crate were replaced by this helper.

The rebuilt `libinputflinger.so` also carries the existing WeChat
ActivityEmbedding 4-byte patch in `DroidloomInput::inject` (`bl
injectInputEventToApplication@plt` -> `bl injectInputEvent`, now at file
offset `0x3cd680` in the rebuilt library).

- Release: `KIDult2226/droidloom` tag `y900-inputflinger-20261224`
- Source fix commit: `dc79bb7c976aa1f0793d89d720885d9477e88eb8`
- Binary SHA-256:
  `90c827c5116e4192aa041a9e9fc877477b0a76406d4e4b06c66c87c50b1f6159`
- Build ID: `92ecf0dfc15893076ee0edbd1d7105d9`
- Old directly-patched runtime copy SHA-256:
  `3b51b58b6f667162bbb718135271384bbb51966cd99c1b641b7b25269c0e5ee7`

## Install / rollback

Recommended: install `droidloom-y900-inputflinger` from `[y900-local]`. Its
pacman hooks write `/usr/local/share/droidloom/libinputflinger.so` and replace
the existing `/etc/droidloom/cell.json` override whose target is
`/system/lib64/libinputflinger.so`; removal restores the previous source
(`/usr/lib/droidloom/current/lib64/libinputflinger.so` by default). Restart
DroidLoom or reboot after install/upgrade so the cell remounts the override.

Manual release helper:

```sh
sudo ./apply-inputflinger.sh ./libinputflinger.so --restart
```

`droidloom-image` upgrades can rewrite `cell.json` and drop Y900 overrides
(the same known behavior as the icon overlay); re-run the package hook/helper
after such an upgrade. The release binary is built and host-tested; on-board
acceptance after installation is pending.
