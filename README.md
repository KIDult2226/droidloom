# DroidLoom Y900 v75 milestone hand-off

**State: prepared for review only; not a formal release.** This hand-off is for the Y900 milestone whose installed core packages report `0.1.0-75`. It does not authorize a device update or publish a GitHub release.

## Candidate artifacts

The four core packages are staged at `release-artifacts/v75/packages/`. `release-artifacts/v75/release-manifest.json` records package metadata, sizes and SHA-256; verify with:

```sh
cd release-artifacts/v75
sha256sum -c SHA256SUMS
```

The staged files are hard links to the audited originals in `/home/kidult226/Y900/private/work/droidloom-v75-packages/` (same filesystem). Copy them before moving this tree to another filesystem. They include the package-embedded license/notice files. Their package metadata reports `Unknown Packager`; reproducible-build attestation is not established.

| Package | Installed on Y900 | Candidate |
|---|---:|---|
| `droidloom-base` | `0.1.0-75` | `0.1.0-75` |
| `droidloom-image` | `0.1.0-75` | `0.1.0-75` |
| `droidloom-runtime` | `0.1.0-75` | `0.1.0-75` |
| `droidloom-gui` | `0.1.0-75` | `0.1.0-75` |

This is a version-level match, not proof that the installed device bytes are identical to these candidate archives. The candidates came from the v75 package build output; package build logs reference the `droidloom-rebase-v75` source tree at `49429fe88e7a18e7e98478241b6a46ea7332c399` (`y900/rebase-v75`). The repository tag `v0.1.0-75` points instead to `a19998fe4f10083b4db4fd4feaf97a17943e5058`; the tag is not the candidate's source commit.

## Not included — must be resolved before a complete stack release

The installed system additionally reports:

- `droidloom-microg 0.3.19.252432-75`
- `droidloom-superdrag 1.0.0-20`
- `droidloom-y900-icon-overlay 1.0.0-1`
- `droidloom-y900-inputflinger 1.0.0-1`
- `droidloom-y900-notification-sound 1.0.0-3`

No matching package archives were found in the inspected v75 package folder or the `ylp-release-2027-01-01.1` directory. Do not reconstruct or distribute these from the live device. The rootfs integration owner must provide their original authorized build outputs and licensing/provenance evidence, or explicitly define them as separately injected dependencies.

The GUI archive in `ylp-release-2027-01-01.1` is **not** the staged candidate: its SHA-256 is `49874d68c28878ba5be838b85bb8b6bc27257209faeca9f6e55f719252c2b4ff`; the v75 package-folder GUI is `f19b5b0a0308cbf31306fbc877a993ee1593387d7e85df24d5bf5c053bb68aaf`. The `ylp-release-2027-01-01.1/SHA256SUMS` also lists many files absent from that directory, so that directory is not a complete/valid release source. Do not silently substitute its GUI artifact.

## Rootfs integration and privacy boundary

- Consume the four staged archives as package files, preserving their package paths and license payloads. The rootfs owner should resolve dependencies and installation ordering from the `.PKGINFO`; do not treat this document as an install script.
- **Do not copy the device's `/etc/droidloom/cell.json` into a distributable image.** It includes host UID/runtime paths, a user-specific IME update path, and a mutable `/var/lib/tb522fu/droidloom-mem-poc/vendor.raw.img` reference. Generate a clean cell config from the package template (`/usr/share/droidloom/cell-template.json`) and explicitly inject only deployment-local values at image assembly time.
- The cell config maps package-owned Android overlay/compatibility payloads (including `DroidloomFrameworkDisplayOverlay.apk` and the notification sound) and Mesa libraries. Keep those package payloads; do not export live `/var/lib` state or the mutable vendor image. If the rootfs needs a modified vendor image, the owner must build and license it from the corresponding source, rather than copy the device's instance.
- `share_user_folders`, `host_uid`, `data_dir`, `runtime_dir`, subordinate IDs, mount paths and the graphics/render-node choice are deployment policy. Set them per target, not from this tablet's cell config.
- The four archives carry Android/Mesa/DroidLoom third-party notices and license directories. This is evidence that notices are present, **not** a complete legal clearance. Review `THIRD_PARTY.md`/embedded notices and especially the separately packaged microG and overlay packages before release. Do not bundle credentials, account data, user folders, IME state, logs or other live-device data.

## Release gate

Do not publish or move tags yet. The full installed set is incomplete in the candidate bundle, the package-vs-installed byte identity is not established, and the release-directory checksums are inconsistent. Complete the missing authorized package/provenance inputs, perform legal/privacy review, verify the final integrated rootfs and its clean generated config, then have the release owner make an explicit publication decision. This work did not change the tablet, `y900-porting`, or `y900-local-pkgs` and did not publish anything.
