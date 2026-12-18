# Android prng_seeder and hw_random on mainline (2026-12-14)

Observed: init logs `prng_seeder: Hanging forever because setup failed: Timed out opening hwrng /dev/hw_random` on every cell start.

Host:
- `/dev/hwrng` char 10,183; `/dev/hw_random` absent.
- `/sys/class/misc/hw_random/dev` = 10:183; rng_current=smccc_trng, rng_available="smccc_trng qcom_hwrng none".

Image:
- `/system/etc/ueventd.rc`: `/dev/hw_random 0400 prng_seeder prng_seeder`.
- `/system/bin/prng_seeder` contains `SOURCE=/dev/hw_random` and the failure message above; it hangs rather than seeding.
- ueventd coldboot takes 0.026 s and creates no node: the cell `/dev` is a synthetic tmpfs built by `droidloom-supervisor` (`runtime/droidloom-supervisor/src/development.rs`, `create_private_dev`), and mainline names the misc device `hwrng`, not Android's `hw_random`. No /dev/hwrng exists in the cell either.

Proof of the correct wiring (no fake entropy):
- Created `/dev/hw_random` c 10 183 mode 0400 owner 1092:1092 inside the running cell's tmpfs (via /proc/<cell init>/root/dev, root).
- `setprop ctl.restart prng_seeder`.
- New prng_seeder (host pid 22092, uid 1092) holds fd 3 -> /dev/hw_random and idles in epoll_wait; no further "Hanging forever" lines.

Upstream gap: 0.1.0-66 (and main at 2026-12-12) has no hw_random device in `basic_device_operations()` or `create_private_dev()`. Patch applied locally to `create_private_dev`: read `/sys/class/misc/hw_random/dev`, `make_device_node(..., "400")`, `chown 1092:1092`; skipped when the host has no hw_random.

Security: cell-only node; host /dev/hwrng inode and permissions untouched; mode 0400 and owner prng_seeder only; only random bytes are exposed, no other host access. Not a fallback to /dev/random or a spoofed source.

Test: systemd drop-in for droidloomd points `--supervisor` at the locally built patched binary, cell started with the normal `/etc/droidloom/cell.json`; verify journal, node ownership, seeder fd; then remove the drop-in and restart the original unit.
