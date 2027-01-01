//! CPU worker profile and post-resolution GPU async-compute policy (3C-39).
//!
//! Enforces three hard safety invariants across Auto, Safe, Custom, and restored
//! persisted settings:
//! 1. Donor Safe's `(5 workers, async_compute: true)` pair is unconditionally rejected.
//! 2. Intel GPUs (Battlemage B580/B570, Alchemist A770/A750/A580, Intel UMA B390/130V),
//!    any UMA adapter, and unknown GPUs (`vendor_id == 0`) fail closed AFTER profile
//!    resolution: `async_compute` is forced `false` (never emitting an enabling
//!    `LARP_ASYNC_COMPUTE_QUEUE`), while B580 preserves its 8 subrender workers and
//!    `LARP_DSTORAGE_WORKERS` is left untouched.
//! 3. `> 5` subrender workers with `async_compute: true` is NEVER forced or emitted
//!    on ANY GPU (including NVIDIA and AMD).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::doctor::{GpuVendor, HardwareInfo};

pub const STOCK_SUBRENDER_WORKERS: u32 = 5;
pub const MAX_SUBRENDER_WORKERS: u32 = 8;
pub const ASYNC_COMPUTE_ENV_KEY: &str = "LARP_ASYNC_COMPUTE_QUEUE";
pub const SUBRENDER_WORKERS_ENV_KEY: &str = "LARP_SUBRENDER_WORKERS";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CpuProfilePreset {
    #[default]
    Auto,
    Safe,
    Custom,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CpuTopology {
    pub brand: Option<String>,
    pub logical_cores: usize,
    pub performance_cores: Option<usize>,
    pub efficiency_cores: Option<usize>,
}

impl CpuTopology {
    pub fn from_hardware(hw: &HardwareInfo) -> Self {
        Self {
            brand: None,
            logical_cores: hw.logical_cores,
            performance_cores: None,
            efficiency_cores: None,
        }
    }

    pub fn is_hybrid_pe(&self) -> bool {
        if let (Some(p), Some(e)) = (self.performance_cores, self.efficiency_cores) {
            return p > 0 && e > 0;
        }
        let Some(brand) = self.brand.as_deref() else {
            return false;
        };
        let low = brand.to_ascii_lowercase();
        low.contains("intel")
            && (low.contains("core ultra")
                || low.contains("12th gen")
                || low.contains("13th gen")
                || low.contains("14th gen")
                || low.contains("i5-12")
                || low.contains("i7-12")
                || low.contains("i9-12")
                || low.contains("i5-13")
                || low.contains("i7-13")
                || low.contains("i9-13")
                || low.contains("i5-14")
                || low.contains("i7-14")
                || low.contains("i9-14"))
    }
}

/// Request / persisted settings input before post-resolution GPU & pair-cap policy.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CpuProfileRequest {
    pub preset: CpuProfilePreset,
    pub custom_workers: Option<u32>,
    pub requested_async_compute: Option<bool>,
}

/// Effective post-resolution CPU + async-compute decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedCpuProfile {
    pub preset: CpuProfilePreset,
    pub subrender_workers: u32,
    pub requested_async_compute: bool,
    pub async_compute: bool,
    pub async_compute_vetoed: bool,
    pub veto_reason: Option<String>,
    /// Explicitly emitted `LARP_SUBRENDER_WORKERS` value when the launcher must
    /// pin workers (e.g. Safe, explicit Custom, or clamping to 5 when discrete
    /// NVIDIA/AMD enables async_compute on a >=12T CPU). `None` leaves the
    /// runtime's native adaptive default intact (e.g. 8 workers on B580 + 8C/16T).
    pub emit_subrender_workers: Option<u32>,
    /// Always `None`: `LARP_DSTORAGE_WORKERS` is never modified by CPU profile policy.
    pub emit_dstorage_workers: Option<u32>,
}

impl ResolvedCpuProfile {
    /// Returns the `LARP_*` env overrides this profile wants to set (never includes
    /// `LARP_DSTORAGE_WORKERS`, and never includes an enabling `LARP_ASYNC_COMPUTE_QUEUE`
    /// when `self.async_compute` is `false`).
    pub fn env_overrides(&self) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        if let Some(w) = self.emit_subrender_workers {
            out.push((SUBRENDER_WORKERS_ENV_KEY, w.to_string()));
        }
        if self.async_compute {
            debug_assert!(
                self.subrender_workers <= STOCK_SUBRENDER_WORKERS,
                "invariant violation: > 5 workers with async_compute=true"
            );
            out.push((ASYNC_COMPUTE_ENV_KEY, "1".to_owned()));
        }
        out
    }
}

/// Returns `true` when `val` would enable or request hardware async compute in
/// `crates/larp-gpu/src/queues.rs` (`1`, `on`, `true`, `yes`, `auto`).
pub fn is_enabling_async_compute_value(val: &str) -> bool {
    matches!(
        val.trim().to_ascii_lowercase().as_str(),
        "1" | "on" | "true" | "yes" | "auto"
    )
}

/// Returns `true` for known Intel UMA device IDs (`0x7dxx`, `0x64a0`, `0xb080`).
pub fn is_known_intel_uma_device(vendor_id: u32, device_id: u32) -> bool {
    vendor_id == 0x8086
        && ((device_id & 0xff00) == 0x7d00 || matches!(device_id, 0x64a0 | 0xb080))
}

/// Returns `true` when the GPU MUST veto `async_compute` (`LARP_ASYNC_COMPUTE_QUEUE`):
/// - All Intel GPUs (Battlemage B580 `8086:e20b`, Alchemist A770/A750/A580, Intel UMA B390/130V)
/// - Any UMA adapter
/// - Unknown GPU (`vendor_id == 0` or `GpuVendor::Unknown`, fail-closed)
pub fn gpu_vetoes_async_compute(hw: &HardwareInfo) -> bool {
    hw.vendor_id == 0
        || hw.vendor == GpuVendor::Unknown
        || hw.vendor_id == 0x8086
        || hw.vendor == GpuVendor::Intel
        || hw.is_uma
        || is_known_intel_uma_device(hw.vendor_id, hw.device_id)
}

/// Matches `apps/larp/src/subrender.rs::default_workers`: `(logical_threads / 2).clamp(5, 8)`,
/// with unknown CPU (`0` logical cores) failing safe to stock `5`.
/// On Intel hybrid P/E CPUs with explicit P-core counts, scales from `performance_cores`
/// clamped to `5..=8` (preserving 8 workers on 8P+E and >=16T CPUs).
pub fn default_subrender_workers(cpu: &CpuTopology) -> u32 {
    if cpu.logical_cores == 0 {
        return STOCK_SUBRENDER_WORKERS;
    }
    if cpu.is_hybrid_pe()
        && let Some(p_cores) = cpu.performance_cores
        && p_cores > 0
    {
        return (p_cores as u32).clamp(STOCK_SUBRENDER_WORKERS, MAX_SUBRENDER_WORKERS);
    }
    ((cpu.logical_cores / 2) as u32).clamp(STOCK_SUBRENDER_WORKERS, MAX_SUBRENDER_WORKERS)
}

/// Resolves the effective CPU worker count and `async_compute` policy.
///
/// GPU vetoes and the `(> 5 workers, async_compute: true)` prohibition are ALWAYS
/// enforced AFTER initial profile resolution so Safe, Custom, restored persisted
/// settings, and unknown CPU/GPU states can never bypass them.
pub fn resolve_cpu_profile(
    req: &CpuProfileRequest,
    cpu: &CpuTopology,
    hw: &HardwareInfo,
) -> ResolvedCpuProfile {
    let runtime_default_workers = default_subrender_workers(cpu);

    // Step 1: Initial profile resolution (before post-resolution vetoes).
    let (subrender_workers, mut async_compute, mut emit_subrender_workers, requested_async_compute) =
        match req.preset {
            CpuProfilePreset::Safe => {
                // Reject donor Safe's `(5 workers, async_compute: true)` pair.
                // Safe never enables async_compute, even if persisted state asked for it.
                let requested = req.requested_async_compute.unwrap_or(false);
                (
                    STOCK_SUBRENDER_WORKERS,
                    false,
                    Some(STOCK_SUBRENDER_WORKERS),
                    requested,
                )
            }
            CpuProfilePreset::Auto => {
                let requested = req.requested_async_compute.unwrap_or(false);
                (runtime_default_workers, requested, None, requested)
            }
            CpuProfilePreset::Custom => {
                let requested = req.requested_async_compute.unwrap_or(false);
                let workers = req
                    .custom_workers
                    .map(|w| w.clamp(STOCK_SUBRENDER_WORKERS, MAX_SUBRENDER_WORKERS))
                    .unwrap_or(runtime_default_workers);
                let emit = req
                    .custom_workers
                    .map(|w| w.clamp(STOCK_SUBRENDER_WORKERS, MAX_SUBRENDER_WORKERS));
                (workers, requested, emit, requested)
            }
        };

    // Step 2: Post-resolution safety vetoes (ALWAYS applied last).
    let mut async_compute_vetoed = false;
    let mut veto_reason = None;

    if req.preset == CpuProfilePreset::Safe && requested_async_compute {
        async_compute = false;
        async_compute_vetoed = true;
        veto_reason = Some(
            "Safe CPU profile rejects async_compute (donor Safe 5-worker/async_compute pair is disallowed)."
                .to_owned(),
        );
    }

    if gpu_vetoes_async_compute(hw) {
        if async_compute || requested_async_compute {
            async_compute_vetoed = true;
            veto_reason = Some(if hw.vendor_id == 0 || hw.vendor == GpuVendor::Unknown {
                "Unknown GPU adapter (vendor_id=0): async_compute fails closed to OFF.".to_owned()
            } else if hw.is_uma || is_known_intel_uma_device(hw.vendor_id, hw.device_id) {
                "Intel UMA / integrated GPU: async_compute is vetoed to OFF.".to_owned()
            } else {
                "Intel Arc GPU: async_compute (LARP_ASYNC_COMPUTE_QUEUE) is vetoed to OFF to preserve stability and 8-worker Battlemage pacing.".to_owned()
            });
        }
        async_compute = false;
    }

    if cpu.logical_cores == 0 {
        if async_compute || (requested_async_compute && !async_compute_vetoed) {
            async_compute_vetoed = true;
            veto_reason = Some(
                "Unknown CPU topology (logical_cores=0): async_compute fails closed to OFF."
                    .to_owned(),
            );
        }
        async_compute = false;
    }

    // Step 3: Cross-vendor invariant: NEVER allow `> 5` workers with `async_compute: true`
    // on ANY GPU (including discrete NVIDIA and AMD).
    if async_compute && subrender_workers > STOCK_SUBRENDER_WORKERS {
        async_compute = false;
        async_compute_vetoed = true;
        veto_reason = Some(format!(
            "async_compute is disabled when subrender_workers ({subrender_workers}) > {STOCK_SUBRENDER_WORKERS}."
        ));
    }

    // Whenever async_compute remains enabled (only possible on discrete NVIDIA/AMD with
    // known CPU topology and workers <= 5), unconditionally pin `LARP_SUBRENDER_WORKERS=5`
    // so `larp.exe` cannot auto-scale above 5 workers (including hybrid P/E CPUs where
    // `p_cores == 5` and `logical_cores >= 12`).
    if async_compute {
        emit_subrender_workers = Some(STOCK_SUBRENDER_WORKERS);
    }

    ResolvedCpuProfile {
        preset: req.preset,
        subrender_workers,
        requested_async_compute,
        async_compute,
        async_compute_vetoed,
        veto_reason,
        emit_subrender_workers,
        emit_dstorage_workers: None,
    }
}

/// Extracts any CPU worker / async-compute intent from validated custom/persisted env vars
/// and resolves it through [`resolve_cpu_profile`] with post-resolution GPU vetoes.
pub fn resolve_from_custom_env(
    custom_env: &BTreeMap<String, String>,
    hw: &HardwareInfo,
) -> ResolvedCpuProfile {
    let custom_workers = custom_env
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(SUBRENDER_WORKERS_ENV_KEY))
        .and_then(|(_, v)| v.trim().parse::<u32>().ok());
    let requested_async = custom_env
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(ASYNC_COMPUTE_ENV_KEY))
        .map(|(_, v)| is_enabling_async_compute_value(v));

    let preset = if custom_workers.is_some() || requested_async.is_some() {
        CpuProfilePreset::Custom
    } else {
        CpuProfilePreset::Auto
    };

    let req = CpuProfileRequest {
        preset,
        custom_workers,
        requested_async_compute: requested_async,
    };
    let cpu = CpuTopology::from_hardware(hw);
    resolve_cpu_profile(&req, &cpu, hw)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hw(vendor_id: u32, device_id: u32, vram_mb: u64, is_uma: bool, logical_cores: usize) -> HardwareInfo {
        HardwareInfo {
            gpu_name: Some("Test GPU".to_owned()),
            vendor: GpuVendor::from_pci_id(vendor_id),
            vendor_id,
            device_id,
            vram_mb,
            is_uma,
            local_budget_mb: vram_mb,
            driver_version: "32.0.101.9261".to_owned(),
            rebar_status: "Enabled".to_owned(),
            logical_cores,
            total_ram_mb: 32_768,
            commit_limit_mb: 49_152,
            os_version: "Windows 11".to_owned(),
        }
    }

    #[test]
    fn b580_amd_8c16t_preserves_8_workers_vetoes_async_compute_and_keeps_dstorage_unchanged() {
        let b580 = hw(0x8086, 0xe20b, 12_288, false, 16);
        let ryzen_5700x = CpuTopology {
            brand: Some("AMD Ryzen 7 5700X 8-Core Processor".to_owned()),
            logical_cores: 16,
            performance_cores: None,
            efficiency_cores: None,
        };

        // Default Auto profile: 8 workers, async_compute=false, DSTORAGE_WORKERS untouched.
        let auto = resolve_cpu_profile(&CpuProfileRequest::default(), &ryzen_5700x, &b580);
        assert_eq!(auto.subrender_workers, 8);
        assert!(!auto.async_compute);
        assert!(!auto.async_compute_vetoed);
        assert_eq!(auto.emit_dstorage_workers, None);
        assert!(
            auto.env_overrides()
                .iter()
                .all(|(k, _)| *k != ASYNC_COMPUTE_ENV_KEY && *k != "LARP_DSTORAGE_WORKERS")
        );

        // Safe rejects donor's (5 workers, async_compute: true) pair.
        let safe = resolve_cpu_profile(
            &CpuProfileRequest {
                preset: CpuProfilePreset::Safe,
                custom_workers: None,
                requested_async_compute: Some(true),
            },
            &ryzen_5700x,
            &b580,
        );
        assert_eq!(safe.subrender_workers, 5);
        assert!(!safe.async_compute);
        assert!(safe.async_compute_vetoed);
        assert_eq!(safe.emit_dstorage_workers, None);

        // Restored persisted settings with stale async_compute: true are vetoed to false on B580
        // while still preserving 8 workers.
        let restored = resolve_cpu_profile(
            &CpuProfileRequest {
                preset: CpuProfilePreset::Auto,
                custom_workers: None,
                requested_async_compute: Some(true),
            },
            &ryzen_5700x,
            &b580,
        );
        assert_eq!(restored.subrender_workers, 8);
        assert!(!restored.async_compute);
        assert!(restored.async_compute_vetoed);
        assert!(restored.veto_reason.is_some());
        assert_eq!(restored.emit_dstorage_workers, None);
    }

    #[test]
    fn b580_intel_hybrid_pe_cpu_vetoes_async_compute_and_scales_workers_safely() {
        let b580 = hw(0x8086, 0xe20b, 12_288, false, 24);
        let hybrid_8p8e = CpuTopology {
            brand: Some("13th Gen Intel(R) Core(TM) i7-13700K".to_owned()),
            logical_cores: 24,
            performance_cores: Some(8),
            efficiency_cores: Some(8),
        };
        assert!(hybrid_8p8e.is_hybrid_pe());

        let auto = resolve_cpu_profile(
            &CpuProfileRequest {
                preset: CpuProfilePreset::Auto,
                custom_workers: None,
                requested_async_compute: Some(true),
            },
            &hybrid_8p8e,
            &b580,
        );
        assert_eq!(auto.subrender_workers, 8);
        assert!(!auto.async_compute);
        assert!(auto.async_compute_vetoed);
        assert_eq!(auto.emit_dstorage_workers, None);

        // 6P+8E hybrid still stays within 5..=8 and vetoes async_compute on B580.
        let hybrid_6p8e = CpuTopology {
            brand: Some("13th Gen Intel(R) Core(TM) i5-13600K".to_owned()),
            logical_cores: 20,
            performance_cores: Some(6),
            efficiency_cores: Some(8),
        };
        let res6 = resolve_cpu_profile(
            &CpuProfileRequest {
                preset: CpuProfilePreset::Custom,
                custom_workers: Some(5),
                requested_async_compute: Some(true),
            },
            &hybrid_6p8e,
            &b580,
        );
        assert_eq!(res6.subrender_workers, 5);
        assert!(!res6.async_compute);
        assert!(res6.async_compute_vetoed);
    }

    #[test]
    fn alchemist_and_intel_uma_always_veto_async_compute() {
        let cpu = CpuTopology {
            brand: Some("AMD Ryzen 7 5700X".to_owned()),
            logical_cores: 16,
            ..Default::default()
        };
        let cards = [
            ("A770", hw(0x8086, 0x56a0, 16_384, false, 16)),
            ("A750", hw(0x8086, 0x56a1, 8_192, false, 16)),
            ("A580", hw(0x8086, 0x56a2, 8_192, false, 16)),
            ("UMA B390", hw(0x8086, 0xb080, 128, true, 16)),
            ("UMA 130V", hw(0x8086, 0x64a0, 128, true, 8)),
            // Even if DXGI is_uma probe failed (false), known UMA PCI IDs still veto.
            ("UMA 130V probe-false", hw(0x8086, 0x64a0, 128, false, 8)),
            ("UMA B390 probe-false", hw(0x8086, 0xb080, 128, false, 16)),
        ];

        for (label, card) in cards {
            for preset in [CpuProfilePreset::Auto, CpuProfilePreset::Safe, CpuProfilePreset::Custom] {
                let res = resolve_cpu_profile(
                    &CpuProfileRequest {
                        preset,
                        custom_workers: Some(5),
                        requested_async_compute: Some(true),
                    },
                    &cpu,
                    &card,
                );
                assert!(
                    !res.async_compute,
                    "{label} ({preset:?}) must force async_compute=false"
                );
                assert!(
                    res.async_compute_vetoed,
                    "{label} ({preset:?}) must record veto when async_compute was requested"
                );
                assert!(
                    res.env_overrides()
                        .iter()
                        .all(|(k, _)| *k != ASYNC_COMPUTE_ENV_KEY),
                    "{label} must never emit enabling LARP_ASYNC_COMPUTE_QUEUE"
                );
            }
        }
    }

    #[test]
    fn nvidia_and_amd_reject_donor_safe_and_never_allow_gt5_workers_with_async_compute() {
        let cpu16 = CpuTopology {
            brand: Some("AMD Ryzen 7 5700X".to_owned()),
            logical_cores: 16,
            ..Default::default()
        };
        let rtx5060 = hw(0x10de, 0x2d05, 8_192, false, 16);
        let rx7600 = hw(0x1002, 0x7480, 8_192, false, 16);

        for (label, card) in [("NVIDIA RTX 5060", rtx5060), ("AMD RX 7600", rx7600)] {
            // Safe preset ALWAYS rejects donor (5, true) pair.
            let safe = resolve_cpu_profile(
                &CpuProfileRequest {
                    preset: CpuProfilePreset::Safe,
                    custom_workers: None,
                    requested_async_compute: Some(true),
                },
                &cpu16,
                &card,
            );
            assert_eq!(safe.subrender_workers, 5, "{label} Safe workers");
            assert!(!safe.async_compute, "{label} Safe must reject async_compute=true");

            // Custom with > 5 workers + async_compute=true MUST veto async_compute.
            for workers in [6u32, 7, 8] {
                let custom = resolve_cpu_profile(
                    &CpuProfileRequest {
                        preset: CpuProfilePreset::Custom,
                        custom_workers: Some(workers),
                        requested_async_compute: Some(true),
                    },
                    &cpu16,
                    &card,
                );
                assert_eq!(custom.subrender_workers, workers);
                assert!(
                    !custom.async_compute,
                    "{label} must NEVER allow {workers} workers with async_compute=true"
                );
                assert!(custom.async_compute_vetoed);
            }

            // Custom with Auto/unset workers on 16T CPU (resolves to 8) + async_compute=true
            // MUST also veto async_compute so >5 workers + async_compute never happens.
            let auto_req = resolve_cpu_profile(
                &CpuProfileRequest {
                    preset: CpuProfilePreset::Auto,
                    custom_workers: None,
                    requested_async_compute: Some(true),
                },
                &cpu16,
                &card,
            );
            assert_eq!(auto_req.subrender_workers, 8);
            assert!(!auto_req.async_compute);
            assert!(auto_req.async_compute_vetoed);

            // Explicit Custom with 5 workers + async_compute=true IS permitted on discrete NV/AMD
            // and explicitly emits LARP_SUBRENDER_WORKERS=5 so runtime cannot auto-bump to 8.
            let custom5 = resolve_cpu_profile(
                &CpuProfileRequest {
                    preset: CpuProfilePreset::Custom,
                    custom_workers: Some(5),
                    requested_async_compute: Some(true),
                },
                &cpu16,
                &card,
            );
            assert_eq!(custom5.subrender_workers, 5);
            assert!(custom5.async_compute);
            assert!(!custom5.async_compute_vetoed);
            assert_eq!(custom5.emit_subrender_workers, Some(5));
            let env = custom5.env_overrides();
            assert!(env.contains(&(ASYNC_COMPUTE_ENV_KEY, "1".to_owned())));
            assert!(env.contains(&(SUBRENDER_WORKERS_ENV_KEY, "5".to_owned())));
        }
    }

    #[test]
    fn unknown_cpu_and_unknown_gpu_fail_closed() {
        let unknown_cpu = CpuTopology {
            brand: None,
            logical_cores: 0,
            performance_cores: None,
            efficiency_cores: None,
        };
        let unknown_gpu = hw(0, 0, 0, false, 0);

        let res = resolve_cpu_profile(
            &CpuProfileRequest {
                preset: CpuProfilePreset::Custom,
                custom_workers: None,
                requested_async_compute: Some(true),
            },
            &unknown_cpu,
            &unknown_gpu,
        );
        assert_eq!(res.subrender_workers, STOCK_SUBRENDER_WORKERS);
        assert!(!res.async_compute);
        assert!(res.async_compute_vetoed);
        assert_eq!(res.emit_dstorage_workers, None);

        // Even with a known 16T CPU, unknown GPU (vendor_id == 0) still fails closed.
        let known_cpu = CpuTopology {
            brand: Some("AMD Ryzen 7 5700X".to_owned()),
            logical_cores: 16,
            ..Default::default()
        };
        let res2 = resolve_cpu_profile(
            &CpuProfileRequest {
                preset: CpuProfilePreset::Custom,
                custom_workers: Some(5),
                requested_async_compute: Some(true),
            },
            &known_cpu,
            &unknown_gpu,
        );
        assert!(!res2.async_compute);
        assert!(res2.async_compute_vetoed);

        // Even with discrete NVIDIA/AMD GPUs, unknown CPU (logical_cores == 0) fails closed.
        for (label, card) in [
            ("NVIDIA RTX 5060", hw(0x10de, 0x2d05, 8_192, false, 0)),
            ("AMD RX 7600", hw(0x1002, 0x7480, 8_192, false, 0)),
        ] {
            for preset in [CpuProfilePreset::Auto, CpuProfilePreset::Custom] {
                let res_cpu0 = resolve_cpu_profile(
                    &CpuProfileRequest {
                        preset,
                        custom_workers: Some(5),
                        requested_async_compute: Some(true),
                    },
                    &unknown_cpu,
                    &card,
                );
                assert!(
                    !res_cpu0.async_compute,
                    "{label} ({preset:?}) with logical_cores=0 must fail closed"
                );
                assert!(res_cpu0.async_compute_vetoed);
                assert!(
                    res_cpu0.veto_reason.as_deref().is_some_and(|r| r.contains("logical_cores=0")),
                    "{label} ({preset:?}) missing logical_cores=0 veto reason: {:?}",
                    res_cpu0.veto_reason
                );
            }
        }
    }

    #[test]
    fn async_compute_always_pins_subrender_workers_to_5_on_hybrid_and_small_cpus() {
        let rtx5060 = hw(0x10de, 0x2d05, 8_192, false, 16);

        // Hybrid P/E CPU with p_cores=5 and logical_cores=16: default_subrender_workers is 5,
        // yet runtime without pin would auto-scale from 16T; must emit Some(5).
        let hybrid_5p = CpuTopology {
            brand: Some("13th Gen Intel(R) Core(TM) i5-13400".to_owned()),
            logical_cores: 16,
            performance_cores: Some(5),
            efficiency_cores: Some(4),
        };
        assert_eq!(default_subrender_workers(&hybrid_5p), STOCK_SUBRENDER_WORKERS);
        let hybrid_res = resolve_cpu_profile(
            &CpuProfileRequest {
                preset: CpuProfilePreset::Auto,
                custom_workers: None,
                requested_async_compute: Some(true),
            },
            &hybrid_5p,
            &rtx5060,
        );
        assert!(hybrid_res.async_compute);
        assert!(!hybrid_res.async_compute_vetoed);
        assert_eq!(hybrid_res.emit_subrender_workers, Some(STOCK_SUBRENDER_WORKERS));
        assert!(
            hybrid_res
                .env_overrides()
                .contains(&(SUBRENDER_WORKERS_ENV_KEY, "5".to_owned()))
        );

        // Standard <= 10T CPU with RTX 5060 and async_compute=true also unconditionally emits Some(5).
        let cpu8 = CpuTopology {
            brand: Some("AMD Ryzen 5 3600".to_owned()),
            logical_cores: 8,
            performance_cores: None,
            efficiency_cores: None,
        };
        let rtx5060_8t = hw(0x10de, 0x2d05, 8_192, false, 8);
        let std_res = resolve_cpu_profile(
            &CpuProfileRequest {
                preset: CpuProfilePreset::Auto,
                custom_workers: None,
                requested_async_compute: Some(true),
            },
            &cpu8,
            &rtx5060_8t,
        );
        assert!(std_res.async_compute);
        assert!(!std_res.async_compute_vetoed);
        assert_eq!(std_res.emit_subrender_workers, Some(STOCK_SUBRENDER_WORKERS));
        assert!(
            std_res
                .env_overrides()
                .contains(&(SUBRENDER_WORKERS_ENV_KEY, "5".to_owned()))
        );
    }

    #[test]
    fn restored_persisted_custom_env_with_stale_async_compute_is_vetoed_on_intel() {
        let b580 = hw(0x8086, 0xe20b, 12_288, false, 16);
        for raw in ["1", "on", "true", "YES", "auto"] {
            let mut env = BTreeMap::new();
            env.insert(ASYNC_COMPUTE_ENV_KEY.to_owned(), raw.to_owned());
            let resolved = resolve_from_custom_env(&env, &b580);
            assert_eq!(resolved.subrender_workers, 8);
            assert!(
                !resolved.async_compute,
                "stale persisted {ASYNC_COMPUTE_ENV_KEY}={raw} must be vetoed on B580"
            );
            assert!(resolved.async_compute_vetoed);
        }
    }
}
