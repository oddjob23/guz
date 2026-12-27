# Contributing to Luma

Thanks for helping keep Luma fast, tiny, safe, and native on Windows 11.

This guide covers code conventions, feature-flag discipline, Day-0 performance budgets, license hygiene, and how to safely contribute a community monitor profile.

---

## Local Setup

- **OS:** Windows 11 (x64)
- **Toolchain:** Rust supporting **Edition 2024** (`x86_64-pc-windows-msvc` target + MSVC Build Tools)
- **Verify:**
  ```powershell
  cargo test --release
  powershell -ExecutionPolicy Bypass -File scripts\perf_report.ps1 -Label pr-check
  ```

Keep unit tests deterministic and strictly free of side-effects on connected monitors (never call `SetVCPFeature` in automated tests).

---

## Rust Code Conventions

Luma is architected for minimal footprint and zero idle CPU:

1. **No async runtime:** Do not introduce `tokio` or other async executors. Use OS threads, `mpsc`/condvars, and the blocking `GetMessageW` event loop when idle.
2. **Avoid heavy crate bloat:** Do not pull in `image`, `serde_json`, `rusqlite`, or legacy `winapi`. Prefer lightweight, purpose-built crates and direct `windows` bindings.
3. **Keep the UI thread non-blocking:** Never run filesystem scans, shell COM calls, process snapshots, or DDC/CI I2C traffic on the UI thread.
4. **Zero per-frame allocations on hot paths:** Keep `FrameTracker` and animation tick loops allocation-free, and reuse scratch buffers in matcher/render paths.
5. **RAII & safe Win32 boundaries:** Wrap handles, registry keys, clipboard locks, and `PHYSICAL_MONITOR` arrays (`DestroyPhysicalMonitors`) in `Drop` guards. Drain window messages outside `wndproc` to prevent `&mut` re-entrancy aliasing.
6. **Hardware safety by default:** Keep factory/reset codes and undocumented vendor VCP registers blocked from automatic writes (see [Monitor Profiles](#how-to-contribute-a-monitor-profile) below).

---

## Feature-Flag Hygiene

All built-in plugins are gated by Cargo features in `Cargo.toml`:

- `plugin-calc`
- `plugin-system`
- `plugin-clipboard`
- `plugin-monitor`
- `plugin-files`

When editing plugin code:

- Guard module declarations, struct fields, and fast-path hooks with `#[cfg(feature = "...")]`.
- Check that both default features and stripped builds compile cleanly (e.g., `cargo check --no-default-features`).
- Keep the `windows` crate feature allowlist in `Cargo.toml` as narrow as possible. If you add a new `Win32_*` feature, explain why it is required and check its binary-size impact with `scripts/perf_report.ps1`.

---

## Day-0 Performance Budgets

Every PR is evaluated against [`PERF_BUDGETS.md`](./PERF_BUDGETS.md):

| Metric | Target | Hard Ceiling |
| :--- | :---: | :---: |
| Stripped release `luma.exe` size | <= 1.1 MB | <= 1.5 MB |
| Idle resident RAM (Working Set / Private) | <= 14 MB / <= 10 MB | <= 20 MB WS |
| Idle CPU (hidden or settled) | 0.00% | <= 0.05% |
| Cold wake (`Alt+Space` → first frame) | <= 12 ms | <= 20 ms |
| Search latency (2,000 indexed items) | <= 2.0 ms | <= 5.0 ms |
| Animation pacing | >= 120 FPS (monitor Hz), p99 <= 8.33 ms | 0 jank frames (>1.25× vsync) |

Run the automated check before submitting:

```powershell
powershell -ExecutionPolicy Bypass -File scripts\perf_report.ps1 -Label <short-label>
```

Include the printed size/section breakdown and smoke telemetry summary in your PR description if your change touches rendering, indexing, dependencies, or background threads. Do **not** commit unrelated edits to `perf/HISTORY.md` unless requested by a maintainer.

---

## License Hygiene (MIT)

Luma is licensed under the [MIT License](./LICENSE). By contributing, you agree that your contributions are released under the MIT License.

- **Do not copy GPL-2.0+ or other copyleft code** into this repository. In particular, do **not** copy source code, capability parsers, or feature tables from `rockowitz/ddcutil` (GPL-2.0+). Studying public VESA MCCS specifications and documenting behavior observed directly on your own hardware is welcome.
- Cite clean-room references or MIT/Apache-2.0/public specifications when adding protocol notes.
- Never commit proprietary vendor installers, DLLs, firmware blobs, or personal serial numbers/logs.

---

## How to Contribute a Monitor Profile

Community monitor profiles live under:

```text
profiles/<vendor>/<PNP>_<MODEL>.yaml
```

Examples:
- `profiles/dell/DEL436F_U3225QE.yaml` (live-verified reference profile)
- `profiles/dell/DEL4184_P2719H.yaml`

### Safe Read-Only Workflow

Never guess writes when discovering a monitor's VCP map. Follow this strictly **read-only** workflow:

1. **Identify the monitor & firmware**
   - Record the EDID PnP ID (e.g., `DEL436F`), vendor, model, native preferred resolution, and active resolution/refresh/HDR mode.
   - Read VCP metadata codes: `0xC8` (controller type), `0xC9` (numeric firmware level), and `0xDF` (MCCS version).
   - **Sanitize** any unit-specific serial number or service tag before committing.
2. **Record GPU, cable, and background software state**
   - Note the GPU model/driver, connection type (DP / HDMI / TB4 / dock / adapter), HDR state, and whether vendor utilities (e.g., Dell DDPM) were running.
   - Test `GetCapabilitiesStringLength` / `CapabilitiesRequestAndCapabilitiesReply`. If it fails (e.g., alternating `0xC0262589` / `0xC026258B`), document the exact `HRESULT` codes and test again with vendor software closed if possible to detect bus contention.
3. **Probe safe VCP registers (read-only)**
   - Read standard MCCS codes with `GetVCPFeatureAndVCPFeatureReply`, recording `cur`, `max`, VCP type, and any transient retries required (e.g., `0xD6` failing on attempt 1 and succeeding on retry).
   - Explicitly record unsupported codes (e.g., `0xC0262584` `VCP_NOT_SUPPORTED` on `0x8D` Audio Mute).
4. **Map enum values via OSD read-diffs only**
   - To identify values for `0x14` (color preset), `0x60` (input source), `0xDC` (display mode), `0x66` (ambient light sensor), or Dell vendor registers (`0xE7` KVM, `0xE8`/`0xE9` PBP/PIP), take a read-only snapshot, change **one** setting via the physical monitor OSD, and take another read-only snapshot to compare the diff.
5. **Mark verification status honestly**
   - Use `verified: true` only for codes/values observed live on real hardware.
   - Mark expected or spec-derived values (such as an untested HDMI or USB-C port) as `verified: false` with a short comment.
6. **Follow the schema in [`profiles/dell/DEL436F_U3225QE.yaml`](./profiles/dell/DEL436F_U3225QE.yaml)**
   - Include `schema_version`, `vendor`, `model`, `edid_pnp_ids`, `verified_firmware_vcp_c9`, `quirks`, `features` (including `experimental` and `unsupported`), and `blocked_reset_codes`.

### Why Reset & Unverified `0xE0..0xFF` Writes Must Stay Blocked

- **Factory/reset and momentary codes (`0x04`, `0x05`, `0x06`, `0x08`, `0x0A`, `0xB0`):** These codes trigger factory resets, luminance/color resets, geometry resets, or momentary scaler commands. Probing or writing them blindly can wipe user calibration or disrupt the active display session.
- **Unverified vendor-specific codes (`0xE0..0xFF`):** Vendor ranges vary across scaler chips and firmware revisions. Undocumented writes in `0xE0..0xFF` can alter factory calibration LUTs, service menus, OSD lock states, or USB standby behavior. Profiles must list these as read-only or `experimental: true` — runtime writes stay disabled unless a user explicitly opts in via `%AppData%\luma\monitor_profiles.toml` (e.g., `allow_experimental_kvm = true` or `allow_experimental_pbp = true`).
- **Firmware flashing is permanently out of scope.** Do not propose or implement monitor firmware flashing; leave updates to the vendor's official signed updater.

### Common Quirks to Watch For and Document

| Quirk | Example (`DEL436F` / U3225QE) | Handling |
| :--- | :--- | :--- |
| **`0x60` duplicate high byte** | DP 1 reads back as `0x0F0F` instead of `0x000F` | Set `vcp_60_duplicate_high_byte: true` (`mask_vcp_60_low_byte = true` in TOML); mask reads with `& 0xFF` and write only the low byte |
| **Bogus `max` on `0x60`** | Reports `max = 0x0E` even though active DP 1 is `0x0F` | Set `ignore_vcp_60_max: true` so valid ports aren't rejected by range checks |
| **Broken capabilities string** | `GetCapabilitiesStringLength` fails 100% with `0xC0262589`/`0xC026258B` on RX 580 + DP HDR + DDPM | Set `skip_caps_string: true` and list the failing GPU/driver combo under `caps_string_unreliable_on` |
| **Transient I2C/AUX errors** | `0xD6` failed attempt 1 (`0xC0262589`), succeeded retry 2 | Document `retry_on_errors`, `min_command_spacing_ms` (50–100 ms), and `max_retries` |
| **Non-MCCS value ranges** | `0x66` ALS reports `cur = 1, max = 1` instead of MCCS `1/2` | Keep marked `experimental: true` until confirmed via OSD toggle diff |
| **Missing optional features** | `0x8D` Audio Mute returns `0xC0262584` (3.5 mm line-out only) | List under `features.unsupported` |

---

## Pull Request Checklist

- [ ] Changes stay strictly scoped and follow the conventions above.
- [ ] New Win32/Cargo features are justified and tested with `cargo test --release`.
- [ ] `scripts/perf_report.ps1` shows no unexplained regression against `PERF_BUDGETS.md`.
- [ ] No GPL-2.0+ or other copyleft code was copied into the repo.
- [ ] Monitor profiles use sanitized metadata, honest `verified` flags, and keep reset / unverified `0xE0..0xFF` codes blocked by default.
