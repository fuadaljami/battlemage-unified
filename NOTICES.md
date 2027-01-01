# Third-Party Notices & Attributions

This file inventories third-party licenses, vendored or ported source components, embedded fonts, runtime/build dependencies, external DLL boundaries, and landed upstream donor attributions present in **Battlemage Unified** at commit `5e23c60`.

It lists only components and revisions actually present at `5e23c60` and excludes reverted experiments, quarantined code, and unbundled optional SDKs.

---

## 1. Project License

**Battlemage Unified** (`larp.exe`, workspace crates, and `larp-launcher.exe`) is licensed under the **GNU General Public License v3.0 or later (`GPL-3.0-or-later`)**.

- Full license text: [`LICENSE`](LICENSE) (GNU General Public License, Version 3, 29 June 2007, Free Software Foundation, Inc.).
- Workspace manifest: `Cargo.toml` (`license = "GPL-3.0-or-later"`).
- Launcher manifest: `apps/larp-launcher/src-tauri/Cargo.toml` (`license = "GPL-3.0-or-later"`).

---

## 2. Vendored & Ported Third-Party Source Components

### AMD / Mesa `addrlib` (MIT)
- **Repository path:** `crates/larp-formats/src/texture.rs`
- **Upstream basis:** Mesa `src/amd/addrlib` (`gfx10addrlib.cpp`, `addrlib2.cpp`, and RB+ micro-tile tables in `gfx10SwizzlePattern.h`).
- **Notice:**
  > Copyright (C) 2007-2026 Advanced Micro Devices, Inc. All rights reserved.
  > SPDX-License-Identifier: MIT
  >
  > Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the "Software"), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the following conditions: the above copyright notice and this permission notice shall be included in all copies or substantial portions of the Software. THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED.

### FFmpeg WMA Pro Decoder & Tables (`LGPL-2.1-or-later`, used under `GPL-3.0-or-later`)
- **Repository paths:** `crates/larp-formats/src/xma.rs`, `crates/larp-formats/src/xma/tables.rs`
- **Upstream basis:** Adapted from FFmpeg `wmaprodec.c` and `libavcodec/wmaprodata.h` (`LGPL-2.1-or-later`, restricted to XMA2 mono/stereo frames, four subframe sizes `512` down to `128`, no LFE channel), redistributed under `GPL-3.0-or-later` as permitted by `LGPL-2.1-or-later`.

### AMD D3D12 Memory Allocator / D3D12MA v3.3.0 (MIT)
- **Repository path:** `crates/larp-gpu/d3d12ma/` (`D3D12MemAlloc.h`, `D3D12MemAlloc.cpp`, `shim.cpp`, `LICENSE.txt`, `NOTICES.txt`; compiled on Windows via `crates/larp-gpu/build.rs`).
- **Version:** `3.3.0` (`2026-11-09`), with repository C++ shim adapted from LarpCity PR `#5691`.
- **Full local files:** [`crates/larp-gpu/d3d12ma/LICENSE.txt`](crates/larp-gpu/d3d12ma/LICENSE.txt) and [`crates/larp-gpu/d3d12ma/NOTICES.txt`](crates/larp-gpu/d3d12ma/NOTICES.txt).
- **Notice:**
  > Copyright (c) 2019-2026 Advanced Micro Devices, Inc. All rights reserved.
  >
  > Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the "Software"), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the following conditions:
  >
  > The above copyright notice and this permission notice shall be included in all copies or substantial portions of the Software.
  >
  > THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
- **Additional notices recorded in `crates/larp-gpu/d3d12ma/NOTICES.txt`:**
  - Dependencies on `microsoft-directx-graphics-samples` (MIT, Copyright (c) 2019 Advanced Micro Devices, Inc.; Copyright (c) Microsoft. All rights reserved.).
  - `gpuopen-librariesandsdks-vulkanmemoryallocator` (MIT, Copyright (c) 2019-2022 Advanced Micro Devices, Inc. All rights reserved.).

### NVIDIA Image Scaling / NIS (MIT)
- **Repository paths:** `crates/larp-gpu/src/nis/NIS_Main.hlsl`, `crates/larp-gpu/src/nis/NIS_Scaler.h`, [`crates/larp-gpu/src/nis/LICENSE.txt`](crates/larp-gpu/src/nis/LICENSE.txt).
- **Notice:**
  > Copyright(c) 2022 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
  >
  > Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files(the "Software"), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and / or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the following conditions :
  >
  > The above copyright notice and this permission notice shall be included in all copies or substantial portions of the Software.
  >
  > THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

### BCPack AVX2 rANS Lane Decoder (`GPL-3.0`)
- **Repository path:** `crates/larp-formats/src/bcpack/avx2.rs`
- **Attribution:** Ported from `DropItLikeItsHot` (`dilih-formats` `bcpack/avx2.rs`), originally from `readmet3xt-lab/foxhound` (`lanes_slice_avx2`, `GPL-3.0`). Runtime-dispatched via `is_x86_feature_detected!("avx2")` with scalar fallback in `super::lanes`.

### Valve Corporation / Mesa ACO GFX10 Opcode Tables (MIT)
- **Repository path:** `crates/larp-shader/src/gfx10/opcodes.rs`
- **Upstream basis:** Generated from Mesa `src/amd/compiler/aco_opcodes.py` (tag `mesa-22.3.0`, GFX10 column).
- **Notice:**
  > Copyright (c) 2018 Valve Corporation
  >
  > Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the "Software"), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the following conditions:
  >
  > The above copyright notice and this permission notice (including the next paragraph) shall be included in all copies or substantial portions of the Software.
  >
  > THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

---

## 3. Embedded UI Fonts (`OFL-1.1`)

### In-Game HUD / Menu Fonts (`crates/larp-gpu/assets/fonts/`)
Staged as `OFL.txt` in release packages. Full license text: [`crates/larp-gpu/assets/fonts/OFL.txt`](crates/larp-gpu/assets/fonts/OFL.txt) (**SIL Open Font License, Version 1.1**). Only these two font families are tracked and embedded in `larp.exe`:

- **Open Sans** (`OpenSans.ttf`) — Copyright 2020 The Open Sans Project Authors (`https://github.com/googlefonts/opensans`).
- **JetBrains Mono** (`JetBrainsMono.ttf`) — Copyright 2020 The JetBrains Mono Project Authors (`https://github.com/JetBrains/JetBrainsMono`).

### Launcher Frontend Variable Fonts (`apps/larp-launcher/package.json`)
Bundled into the desktop launcher UI by Vite (`OFL-1.1` per each installed package's `package.json`):

- `@fontsource-variable/geist` (`5.3.1`, `OFL-1.1`)
- `@fontsource-variable/geist-mono` (`5.3.1`, `OFL-1.1`)
- `@fontsource-variable/jetbrains-mono` (`5.3.1`, `OFL-1.1`)
- `@fontsource-variable/plus-jakarta-sans` (`5.3.1`, `OFL-1.1`)

---

## 4. Shipped Runtime & Build Dependencies Summary

Only dependencies declared in this repository's manifests at `5e23c60` are listed below. For Rust crates whose license is not explicitly annotated in the workspace `Cargo.toml`, consult the respective crate manifest in `Cargo.lock`.

### Engine Workspace (`Cargo.toml`, `crates/*/Cargo.toml`, `apps/larp/Cargo.toml`)
- **Explicitly license-annotated in `Cargo.toml`:**
  - `iced-x86` `1.22.0` (`MIT`) — x86-64 instruction decoding (`larp`, `larp-loader`).
  - `zlib-rs` `0.6.8` (`Zlib`) — pure-Rust SIMD zlib/deflate (`larp-game`, `larp-gpu`, `larp-hle`, `larp-shader`).
  - `opus-pure` `0.2.4` (`BSD-3-Clause`) — pure-Rust Opus audio decoding (`larp-hle`).
  - `mimalloc` `3.7.3` (`MIT`) — global allocator for `larp.exe` (`apps/larp`).
- **Other runtime workspace dependencies:** `anyhow` `1.0.104`, `blake3` `1.8.7`, `clap` `4.6.9`, `memchr` `2.8.3`, `object` `0.41.0`, `thiserror` `2.0.21`, `tracing` `0.1.44`, `tracing-subscriber` `0.3.23`, `walkdir` `2.5.1`, `windows` `0.62.2`, `windows-core` `0.62.2`, `windows-sys` `0.61.2`.
- **Build dependency (`crates/larp-gpu/Cargo.toml`):** `cc` `1` (compiles `d3d12ma/` on Windows).
- **Dynamic system runtime:** `larp.exe` dynamically links the Microsoft Visual C++ 2015–2022 x64 runtime (`VCRUNTIME140.dll` / `MSVCP140.dll`; user-installed redistributable).

### Optional Non-Shipped Engine Build Features
Disabled in plain `release` and `ship` builds:
- **`tracy`** (`crates/larp-tracy/Cargo.toml`, `--features tracy` / `--profile tracy`): `tracy-client` `=0.19.0`, `tracy-client-sys` `=0.30.1` (localhost-only on-demand profiler client).
- **`aftermath`** (`apps/larp/Cargo.toml`, `crates/larp-hle/Cargo.toml`, `crates/larp-gpu/Cargo.toml`, `--features aftermath`): compiles FFI declarations in `crates/larp-gpu/src/aftermath.rs` (API v2.27). Does not bundle NVIDIA Aftermath binaries.
- **`diagnostics`** (`apps/larp`, `larp-core`, `larp-gpu`, `larp-hle`, `larp-loader`, `larp-shader`): internal feature flag only (no additional external crates).
- **`host`** (`crates/larp-shader/Cargo.toml`, enabled by `apps/larp`): enables the optional `windows` crate dependency for host D3D12 checks.

### Desktop Launcher (`apps/larp-launcher/src-tauri/Cargo.toml` & `apps/larp-launcher/package.json`)
- **Rust (Tauri backend):** `serde` `1`, `serde_json` `1`, `sha2` `0.10`, `tauri` `2` (`custom-protocol`), `tauri-plugin-dialog` `2`, `tauri-plugin-single-instance` `2`, `zip` `4` (`deflate`), `windows` `0.62` (Windows target). Build dependencies: `serde_json` `1`, `tauri-build` `2`.
- **Frontend runtime npm dependencies** (versions and licenses verified from installed `node_modules/*/package.json`):
  - `@tauri-apps/api` `2.13.0` (`Apache-2.0 OR MIT`)
  - `@tauri-apps/plugin-dialog` `2.9.0` (`MIT OR Apache-2.0`)
  - `lucide-react` `0.469.0` (`ISC`)
  - `react` `19.3.1` (`MIT`)
  - `react-dom` `19.3.1` (`MIT`)
  - Plus the four `@fontsource-variable/*` packages listed in Section 3.
- **Frontend build-only devDependencies:** `@tailwindcss/vite` `4.3.5` (`MIT`), `@tauri-apps/cli` `2.13.1` (`Apache-2.0 OR MIT`), `@types/react` `19.3.3` (`MIT`), `@types/react-dom` `19.3.0` (`MIT`), `@vitejs/plugin-react` `4.7.0` (`MIT`), `tailwindcss` `4.3.5` (`MIT`), `typescript` `5.9.3` (`Apache-2.0`), `vite` `6.4.6` (`MIT`).

---

## 5. Runtime & External DLL Boundary

### Staged in Release ZIP (Not Tracked in Git)
- **Microsoft DirectX 12 Agility SDK (`1.620.2`):** `bin\D3D12\D3D12Core.dll` and `bin\D3D12\d3d12SDKLayers.dll`, redistributed under the Microsoft DirectX 12 Agility SDK redistributable license. Referenced by `apps/larp/src/agility.rs` and `crates/larp-gpu/src/byteviews.rs`. Setting `LARP_AGILITY=0` falls back to Windows' inbox D3D12 runtime.

### NOT Shipped (User-Supplied or On-Demand External Binaries)
Zero proprietary vendor SDK DLLs or external benchmark binaries are tracked in git or bundled in the release ZIP:

| Component | Target Folder | Files | Source / Boundary |
|---|---|---|---|
| **Intel XeSS / XeFG / XeLL** | `bin\xess\` | `libxess.dll`, `libxess_fg.dll`, `libxell.dll` | User-supplied from official `intel/xess` releases |
| **AMD FidelityFX (FSR)** | `bin\fsr\` | `amd_fidelityfx_dx12.dll`, `amd_fidelityfx_loader_dx12.dll`, `amd_fidelityfx_upscaler_dx12.dll`, `amd_fidelityfx_framegeneration_dx12.dll` | User-supplied from official `GPUOpen-LibrariesAndSDKs/FidelityFX-SDK` releases |
| **NVIDIA DLSS / Streamline** | `bin\dlss\` | `nvngx_dlss.dll`, `nvngx_dlssg.dll`, `sl.interposer.dll` | User-supplied from official `NVIDIA/DLSS` releases |
| **NVIDIA Aftermath** | Beside `larp.exe` or `LARP_AFTERMATH_PATH` | `GFSDK_Aftermath_Lib.x64.dll` | Optional user-supplied DLL; loaded only in `--features aftermath` builds |
| **PortWatch `VIrage` v1.1.2** | Downloaded on demand by launcher | `virage-v1.1.2-headless-win-x64.zip` (`mods\VIrage.asi`, `VIrage-App.exe`) | External `GPL-3.0-or-later` release from `VIrage-bench/VIrage`, fetched strictly over HTTPS with pinned size (`5,167,057` bytes) and SHA-256 verification (`apps/larp-launcher/src-tauri/src/virage.rs`). The runtime contains only a clean single-module C ABI bridge (`sdk/virage.h` v1) in `apps/larp/src/bench_module.rs`. |

---

## 6. Upstream Project & Landed Donor Attributions

### Core Upstream Foundations
- **`larpcity/larp`** (`GPL-3.0-or-later`) — upstream enhanced compatibility layer, shader/GPU work, and community fixes.
- **CNF (`larp` commit `1c2a608`, `GPL-3.0-or-later`)** — original `larp` base (`stock-original`). `crates/larp-gpu/src/host.rs:2776` also adapts a destination-proof check from `CNF-Larp` (`72dadfb`).
- **`Marvisak/VIctory`** (`GPL-3.0-or-later`) — upstream fork foundation.
- **`Darner`** (`tyr0nsur/Darner` / `git.gtahub.st/trustno1/Darner`, `GPL-3.0-or-later` / `GPL-3.0`) — upstream fork foundation.
- **`ivall/xcl`** (`GPL-2.0-only`) — behavioral reference only (for example, the Bink movie-skip idea from XCL PR `#1053`, written anew for VIctory's loader).

### Source-Level Landed Donor Attributions Verified at `5e23c60`
Only components with explicit landed source citations at `5e23c60` are listed:

- **`Darner` (`TrustNo1`, `git.gtahub.st/trustno1/Darner`, release `v2026.12.04.01`, `GPL-3.0` / `GPL-3.0-or-later`):**
  - `crates/larp-loader/src/callhook.rs`, `crates/larp-hle/src/mapmouse.rs`, `crates/larp-hle/src/mousehook.rs`, `crates/larp-hle/src/vehicle.rs`
  - `crates/larp-hle/src/modules/gameinput.rs:2726` (Zettrox `cgbj-controller-hold.patch` / Z-ROX)
  - `crates/larp-game/src/prompts/font.rs`, `crates/larp-hle/src/modules/theme.rs`, `apps/larp/src/nvprofile.rs`, `apps/larp/src/hooks.rs:338`
  - `crates/larp-gpu/src/hdr.rs`, `crates/larp-gpu/src/slfg.rs`, `crates/larp-gpu/src/watch.rs:830`
  - `crates/larp-gpu/src/descriptor/host/stripes.rs:29` (`710852a`), `crates/larp-gpu/src/host/retirement.rs:6` (`ad7b749c`, upstream PR `#274`)
  - `crates/larp-gpu/src/pipeline/samplers.rs:29`, `crates/larp-gpu/src/pipeline/make.rs:3804` (`0a7cc751e`)
  - `crates/larp-shader/src/emit/lower.rs:8641`, `crates/larp-shader/src/emit/by_hash.rs:300` (`210767a8`, landed in `0055d18`)
- **`VIctory` / `Victory-xmem` / `ReVIctory` (`GPL-3.0-or-later`):**
  - `crates/larp-game/src/hooks.rs:348` and `apps/larp/src/hooks.rs:759` (`Victory-xmem` PR `#466`, `vMohammad24`, ported `2026-12-06`)
  - `crates/larp-hle/src/modules/xgamesave.rs:1812`
  - `crates/larp-hle/src/modules/bink.rs:24` (`C-GDev`, fork PR `613` / `75fe122c`, `CuteBooty/victory-8gb`, `lobomfz/VIctory-xmem` `0a4aadf` / `25b1a09`)
  - `crates/larp-hle/src/modules/gameinput/playstation.rs:598` and `crates/larp-hle/src/modules/gameinput/ps5_trigger.rs:4` (`lobomfz/VIctory-xmem#273`)
  - `crates/larp-gpu/src/descriptor/host.rs:4432` (`ReVIctory` `c8e29fa`, `staticman256`, `2026-12-03`; `74ff043` via `stripes.rs`)
  - `crates/larp-shader/src/ir.rs:309,1409,1823` (`VIctory` `077f9da`) and `crates/larp-shader/src/ir.rs:1873` (`slatefield` sparse register-set walk)
  - `crates/larp-gpu/src/shadow/wide_small.rs:13` (`ref-palmline` / `victory-bogdy` `e8e25f0`)
- **`VIscosity` (`FrancescoGelosoEterea/VIscosity`, `d8db7a0`, `marquezini`, `GPL-3.0`):** `crates/larp-hle/src/modules/gameinput/playstation.rs:15,2571`
- **`VIrage-bench/VIrage` (`v1.1.2`, `GPL-3.0-or-later`, external download only):** `apps/larp/src/bench_module.rs` (`ef471db`), `apps/larp-launcher/src-tauri/src/virage.rs` (`535a3fb`, `f99a655`), `apps/larp/src/main.rs` (`b5602b0`, `--port-info` / `--port-prepare`).
- **`larp-more-better` (`GPL-3.0-or-later`):**
  - `crates/larp-gpu/src/shadow/radix.rs:1` and `crates/larp-gpu/src/shadow.rs:56,3736` (`v0.7.0`, `862f596`, via `tequila` `33d96071`)
  - `crates/larp-shader/src/emit/by_hash/rounded_point_samples.rs:2` (PR `#4426`, via `recompdev/tequila` `49973e7`)
- **`recompdev/tequila` (`GPL-3.0`):**
  - `crates/larp-gpu/src/resource.rs:3951` (`49973e7`, via `vodka v0.8.1`), `crates/larp-gpu/src/resource/texture_at_cache.rs:4` (`49973e7`), `crates/larp-shader/src/emit/bitcode/opt/bounded_loops.rs:3`
- **`skuza-oss/vodka` / `VGLALALA/vodka-rdna` (`GPL-3.0` / `GPL-3.0-or-later`):**
  - `crates/larp-hle/src/modules/audiowork.rs:13` (`larpcity/larp#3858`), `crates/larp-gpu/src/shadow/cold_skip.rs:11`, `crates/larp-gpu/src/streamrate.rs:9` (`#1296`)
  - `crates/larp-shader/src/emit/f16native.rs:4` (`b97d1a9`, Intel excluded), `crates/larp-shader/src/emit/shader/nonuniform.rs:2` (`ka1qux/clancy-larp` `d2050385` via `b97d1a9`)
- **`motherforge/mothercore` (`4e6f5f38`, `GPL-3.0-or-later`):** `crates/larp-gpu/src/host.rs:8523,8614,8749`
- **`eikkapine/jaxe` (`amd` `09023980`, via `RedHex` `9ef8e0d3`):** `crates/larp-gpu/src/antilag.rs:6`, `crates/larp-gpu/src/pipeline/make.rs:677,4379` (`warm-bad.txt`)
- **`iceboerg00/larp-amd`:** `crates/larp-shader/src/emit/by_hash.rs:673` (`#720`, `TibixDev`), `crates/larp-shader/src/emit/lower.rs:4016`, `crates/larp-shader/src/emit/bitcode/opt/amd_branches.rs:2,58` (`5414ec2`, `LeagueRaINi` `#1026` via `vodka-rdna` `b97d1a9`, and `hodenbaer` `#1489` / `44b30536`, strictly Windows AMD gated)
- **`larpcity/larp` PRs & weather/shader contributors cited in source:**
  - `#1008` (`samplers.rs:29`), `#1221` (`PandaChanMan`, `GPL-3.0`, `cube_arrays.rs:2`), `#3624` (`fsrfg.rs:16,586`, `dlssfg.rs:2205`, `GPL-3.0-or-later`), `#5409` (`fillclose.rs:279`, `GPL-3.0-or-later`), `#5691` (`d3d12ma/shim.cpp:25`, `crates/larp-gpu/build.rs:28`)
  - `crates/larp-hle/src/weather.rs:51-58`: `lowbit/ps5-gta6-weather` (`GPL-3.0-only`, ported by `boludoz` in PR `#4458`), `FIocker` (PR `#3744`, after `VI-Patch` 3.3 by `ZiZc3`, `TaPiOn-`, `idarius`), and `sov87/larp-weather-fix` (`GPL-3.0-or-later`, ported by `maxdoorman` in PR `#3715`)
- **Additional targeted ports cited in source:**
  - `cool_fox` (`1e316adbe`, `6becc5fc2`): `crates/larp-shader/src/emit/mod.rs:262,275`, `crates/larp-shader/src/emit/bitcode.rs:1431`, `crates/larp-shader/src/emit/lower.rs:20271`
  - `longroad` (`630bdb4` / `VIctory-RTX` `7ef45ba4`): `crates/larp-shader/src/emit/lower.rs:8101,8641`
  - `Kelvaroq` (`0091`): `crates/larp-gpu/src/host.rs:3674`
  - `ref-dilih`: `crates/larp-gpu/src/watermask.rs:2`
  - `ref-larp-b390` (`c1066bab`): `crates/larp-shader/src/emit/buffer_tests.rs:2728`

### Landed Community & Stage 4 Highlights (`40c675c..5e23c60`)
- **`iSan4eZ` (`Co-Authored-By`):** `064347f` (Tier-1 `Wave=NONE` Arc HLSLs with `precise` foliage `SV_Position`), `5046634` (PR `#11` table-hoist default off, `idle_lds_reads`, `one_thread_lds`, `wave_base` SLM fix), `e01da99` (PR `#10` controller map cursor guard), `61aa50b` (PR `#12` BLAS slab/scratch fallback).
- **Stage 4 landed series (`f159cea..5e23c60`):**
  - `0055d18` — `s_ff1_i32_b32` empty-bit mapping via `Bin::AShr` (adapted from Darner `210767a8`, `3B-05`, GH `#24`).
  - `b8b209e`, `c525075`, `2e85acd`, `4e99310` — Battlemage `SmallParts` `136u / 64`-barrier split (`#12`, Gitea `#11`), Intel unit charges (`#11`, `#16`), discrete Battlemage `EMPTY_PS` default (Gitea `#8`), and aborted-list quarantine (`#2246`).
  - `2cf8ba4`, `5eec2a5`, `1fa555b`, `c4230da` — B580 `CreateRootSignature` serialization (`#8`) and strict `GPU_UPLOAD` arenas (`#24`, `#25`).
  - `ef471db`, `535a3fb`, `f99a655`, `b5602b0`, `c2822eb` — single-module `VIrage` v1.1.2 bridge and `#181` CLI flags (external bundle, not shipped).
  - `abb58fe` (`3B-03`), `50f990b` (`3B-04`), `a7aeffe` (`3B-08`), `5e23c60` (`3B-19`), `35de176` (`3B-10`), `0f073fc` (`3A-02`), `30789d8` (`3A-19`), and `3C-*` hardening/audio/input/launcher commits (`755905a..213127b`).

See [`README.md`](README.md) for the broader upstream `larpcity/larp` community contributor list.

---

## 7. Explicitly Not Shipped / Excluded at `5e23c60`

None of the following are included or shipped in this repository or its v0.9.0 release artifact:

- Quarantined `c925f152` code.
- **`VI-Ultrawide`** (not bundled, linked, or redistributed; referenced only as an external troubleshooting link in [`docs/troubleshooting-and-crashes.md`](docs/troubleshooting-and-crashes.md#L102)).
- **`Unbounded` font** (not tracked in `crates/larp-gpu/assets/fonts/` or shipped).
- **`tools/intel/counters/oaprobe.cpp`** (not present in this repository or release).
- **`libopus`**, **`curve25519`**, and **`fast-bcpack`** (Opus decoding uses pure-Rust `opus-pure`; BCPack AVX2 uses `crates/larp-formats/src/bcpack/avx2.rs`).
- **Reverted experiments (removed prior to `5e23c60`):**
  - `Hyperport` `joinwake` TaskGraph wakeup hook (`43ce3fd`, reverted in `4ad774f`).
  - `Hyperport` GPU `cs_5_1` BC texture detile (`0bec397`, reverted in `601ed50`).
  - Wave 3A unlocked `pieces::STATE` / `sparse::SPARSE` allocation path (`18795fa`, reverted in `8b1f75b`).
  - Priority 2A `heapfeed::written` outside `FEED` mutex (`c5ea8d9`, reverted in `ab76148`).
  - Priority 4A–4C Xe2 shader passes (`789d90a`, `57e1347`, `56b6cb4`, `a13c864`, reverted in `b7027f8`, `3f3ac6b`, `df2294a`, `1a52063`).
  - Per-list allocator reset offload (`f826376`, `2ffd89c`, reverted in `86dda6d`, `7b1f5bb`).
  - Branch `#2` Xe2 unified compute root signature (`edf78d9`, `a551924`, reverted in `697d521`).
  - `xe_hpg_6f22_guarded_deep` IGC-hang path (reverted in `3703935`; `b7953a05` `lane_pairs` retained).
  - `W9A-4D` B1/B2 water redirect (reverted in `ae7866c`).
  - Temporary diagnostics (`e3f7d7c` reverted in `488dfbf`; `cff70b8` reverted in `98a377b`).
  - Withheld `shader-replace` hashes.
