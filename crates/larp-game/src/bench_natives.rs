//! Signature-checked native allowlist for the opt-in automated benchmark
//! runner (`LARP_BENCH_ROUTE`).
//!
//! Uses the exact x86-64 prologue + `mov rcx, <id>` immediate + `.pdata`
//! verification layout from `larc-linux`'s reviewed 1.0.2.1 script allowlist.
//!
//! Verified 1.0.2.1 bindings sourced from `git.gtahub.st/Ritchietos/larc-linux`
//! (`nativ64/crates/larp-game` / `larp-native/crates/larp-game/src/cheats/script.rs`,
//! commit `0be4e8f2`). Native argument slots match both `larc-linux` and
//! `git.gtahub.st/cuddlyblanket/larp-frontier` (`crates/larp-script/src/gameplay/bench.rs`).

/// Verified x86-64 script VM handler metadata for build 1.0.2.1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Binding {
    pub native: Native,
    pub entry: usize,
    pub argc: usize,
    pub prefix: &'static [u8],
    pub id_offset: usize,
    pub id: u64,
    pub pdata: usize,
    pub end: u32,
}

impl Binding {
    /// Checks prologue bytes, the cold-block `mov rcx, <id>` immediate, and
    /// the `.pdata` `[begin, end]` entry without executing guest code.
    pub fn matches(&self, mut holds: impl FnMut(usize, &[u8]) -> bool) -> bool {
        if self.id_offset < 2 {
            return false;
        }
        holds(self.entry, self.prefix)
            && holds(self.entry + self.id_offset - 2, &[0x48, 0xb9])
            && holds(self.entry + self.id_offset, &self.id.to_le_bytes())
            && holds(self.pdata, &(self.entry as u32).to_le_bytes())
            && holds(self.pdata + 4, &self.end.to_le_bytes())
    }
}

/// Minimal benchmark-only native allowlist (player ped + camera/environment/timing).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Native {
    PlayerPedId,
    CreateCameraWithParams,
    DestroyCam,
    SetCamActive,
    SetCamCoord,
    SetCamRot,
    RenderScriptCams,
    DoesCamExist,
    IsCamRendering,
    IsScreenFadedIn,
    SetClockTime,
    PauseClock,
    SetWeatherType,
    SetWeatherTypeFrozen,
    SetFocusPosAndVel,
    ClearFocus,
    FreezeEntityPosition,
    GetFrameTime,
    GetGameTimer,
}

pub const ALL: &[Native] = &[
    Native::PlayerPedId,
    Native::CreateCameraWithParams,
    Native::DestroyCam,
    Native::SetCamActive,
    Native::SetCamCoord,
    Native::SetCamRot,
    Native::RenderScriptCams,
    Native::DoesCamExist,
    Native::IsCamRendering,
    Native::IsScreenFadedIn,
    Native::SetClockTime,
    Native::PauseClock,
    Native::SetWeatherType,
    Native::SetWeatherTypeFrozen,
    Native::SetFocusPosAndVel,
    Native::ClearFocus,
    Native::FreezeEntityPosition,
    Native::GetFrameTime,
    Native::GetGameTimer,
];

/// First 16 hex digits of the verified build 1.0.2.1 executable BLAKE3 hash.
pub const BUILD_1_0_2_1_PREFIX: &str = "b99f876b74d4a77f";

/// Whole displaced instructions at `PLAYER_PED_BINDING.entry` (`7` bytes, no RIP-relative ops).
pub const PLAYER_PED_DISPLACED: &[u8] = &[0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x30];

/// `DEFAULT_SCRIPTED_CAMERA` type hash passed to `CREATE_CAMERA_WITH_PARAMS`.
pub const SCRIPTED_CAMERA: u64 = 0x0192_86a9;

/// Verified 1.0.2.1 script-context helper bindings (not part of the 19-entry `ALL` table).
pub const GET_FRAME_COUNT_BINDING: Binding = Binding {
    native: Native::GetFrameTime,
    entry: 0x3e85700,
    argc: 0,
    prefix: b"\x56\x48\x83\xec\x20\x83\x79\x10\x00\x48\x89\xce\x78\x14",
    id_offset: 0x27,
    id: 0x030eff3e882056a7,
    pdata: 0xadd1cec,
    end: 0x3e85734,
};

pub const GET_ID_OF_THIS_THREAD_BINDING: Binding = Binding {
    native: Native::GetGameTimer,
    entry: 0x4468ff0,
    argc: 0,
    prefix: b"\x56\x57\x48\x83\xec\x28\x83\x79\x10\x00\x48\x89\xce\x78\x2b",
    id_offset: 0x3f,
    id: 0x9410969faaada3cb,
    pdata: 0xae0f9cc,
    end: 0x446903c,
};

/// Verified 1.0.2.1 binding for `PLAYER_PED_ID` (from `larc-linux` `cheats/script.rs`).
pub const PLAYER_PED_BINDING: Binding = Binding {
    native: Native::PlayerPedId,
    entry: 0x4504480,
    argc: 0,
    prefix: b"\x56\x57\x53\x48\x83\xec\x30\x83\x79\x10\x00\x48\x89\xce\x78\x37",
    id_offset: 0x4c,
    id: 0x6471f11ff69d8a77,
    pdata: 0xae17244,
    end: 0x45044d9,
};

pub const CREATE_CAMERA_WITH_PARAMS_BINDING: Binding = Binding {
    native: Native::CreateCameraWithParams,
    entry: 0x3ccfee0,
    argc: 8,
    prefix: b"\x56\x57\x48\x83\xec\x58\x83\x79\x10\x00\x48\x89\xce\x78\x67",
    id_offset: 0x7b,
    id: 0xd81d29f467466460,
    pdata: 0xadc2500,
    end: 0x3ccff68,
};

pub const DESTROY_CAM_BINDING: Binding = Binding {
    native: Native::DestroyCam,
    entry: 0x3cd00e0,
    argc: 2,
    prefix: b"\x56\x57\x48\x83\xec\x28\x83\x79\x10\x00\x48\x89\xce\x78\x2e",
    id_offset: 0x42,
    id: 0x2802aebab1981f49,
    pdata: 0xadc253c,
    end: 0x3cd012f,
};

pub const SET_CAM_ACTIVE_BINDING: Binding = Binding {
    native: Native::SetCamActive,
    entry: 0x3cd64a0,
    argc: 2,
    prefix: b"\x56\x57\x48\x83\xec\x28\x83\x79\x10\x00\x48\x89\xce\x78\x2e",
    id_offset: 0x42,
    id: 0x9ec7ff3778d6a435,
    pdata: 0xadc319c,
    end: 0x3cd64ef,
};

pub const SET_CAM_COORD_BINDING: Binding = Binding {
    native: Native::SetCamCoord,
    entry: 0x3cd6540,
    argc: 4,
    prefix: b"\x56\x57\x48\x83\xec\x38\x83\x79\x10\x00\x48\x89\xce\x78\x3d",
    id_offset: 0x51,
    id: 0x611b6219061182be,
    pdata: 0xadc31b4,
    end: 0x3cd659e,
};

pub const SET_CAM_ROT_BINDING: Binding = Binding {
    native: Native::SetCamRot,
    entry: 0x3cd67e0,
    argc: 5,
    prefix: b"\x56\x57\x48\x83\xec\x38\x83\x79\x10\x00\x48\x89\xce\x78\x41",
    id_offset: 0x55,
    id: 0xf52878e69c20597e,
    pdata: 0xadc3208,
    end: 0x3cd6842,
};

pub const RENDER_SCRIPT_CAMS_BINDING: Binding = Binding {
    native: Native::RenderScriptCams,
    entry: 0x3cd5ee0,
    argc: 6,
    prefix: b"\x56\x57\x48\x83\xec\x38\x83\x79\x10\x00\x48\x89\xce\x78\x50",
    id_offset: 0x64,
    id: 0x1b6bd1b0ccd7ee98,
    pdata: 0xadc30d0,
    end: 0x3cd5f51,
};

pub const DOES_CAM_EXIST_BINDING: Binding = Binding {
    native: Native::DoesCamExist,
    entry: 0x3cd0250,
    argc: 1,
    prefix: b"\x56\x57\x48\x83\xec\x28\x83\x79\x10\x00\x48\x89\xce\x78\x31",
    id_offset: 0x45,
    id: 0x89b028fbeac52ba8,
    pdata: 0xadc256c,
    end: 0x3cd02a2,
};

pub const IS_CAM_RENDERING_BINDING: Binding = Binding {
    native: Native::IsCamRendering,
    entry: 0x3cd3ba0,
    argc: 1,
    prefix: b"\x56\x57\x48\x83\xec\x28\x83\x79\x10\x00\x48\x89\xce\x78\x31",
    id_offset: 0x45,
    id: 0x3ac92c60bbea0759,
    pdata: 0xadc2c5c,
    end: 0x3cd3bf2,
};

pub const IS_SCREEN_FADED_IN_BINDING: Binding = Binding {
    native: Native::IsScreenFadedIn,
    entry: 0x3cd48c0,
    argc: 0,
    prefix: b"\x56\x57\x48\x83\xec\x28\x83\x79\x10\x00\x48\x89\xce\x78\x2c",
    id_offset: 0x40,
    id: 0x0430b50dc8065bd9,
    pdata: 0xadc2e0c,
    end: 0x3cd490d,
};

pub const SET_CLOCK_TIME_BINDING: Binding = Binding {
    native: Native::SetClockTime,
    entry: 0x3cd69a0,
    argc: 4,
    prefix: b"\x56\x57\x48\x83\xec\x28\x83\x79\x10\x00\x48\x89\xce\x78\x36",
    id_offset: 0x4a,
    id: 0x04d21127c5ad3a60,
    pdata: 0xadc3244,
    end: 0x3cd69f7,
};

pub const PAUSE_CLOCK_BINDING: Binding = Binding {
    native: Native::PauseClock,
    entry: 0x3cd53c0,
    argc: 1,
    prefix: b"\x56\x57\x48\x83\xec\x28\x83\x79\x10\x00\x48\x89\xce\x78\x2b",
    id_offset: 0x3f,
    id: 0x6d40c881b2e5a6f3,
    pdata: 0xadc2f80,
    end: 0x3cd540c,
};

pub const SET_WEATHER_TYPE_BINDING: Binding = Binding {
    native: Native::SetWeatherType,
    entry: 0x3e920d0,
    argc: 7,
    prefix: b"\x56\x57\x48\x83\xec\x38\x83\x79\x10\x00\x48\x89\xce\x78\x5e",
    id_offset: 0x72,
    id: 0x01f6a4a5a6e8b0e5,
    pdata: 0xadd3408,
    end: 0x3e9214f,
};

pub const SET_WEATHER_TYPE_FROZEN_BINDING: Binding = Binding {
    native: Native::SetWeatherTypeFrozen,
    entry: 0x3e91fc0,
    argc: 1,
    prefix: b"\x56\x57\x48\x83\xec\x28\x83\x79\x10\x00\x48\x89\xce\x78\x2b",
    id_offset: 0x3f,
    id: 0x247eeb5028b53208,
    pdata: 0xadd33e4,
    end: 0x3e9200c,
};

pub const SET_FOCUS_POS_AND_VEL_BINDING: Binding = Binding {
    native: Native::SetFocusPosAndVel,
    entry: 0x446a220,
    argc: 4,
    prefix: b"\x56\x57\x48\x83\xec\x48\x83\x79\x10\x00\x48\x89\xce\x78\x40",
    id_offset: 0x54,
    id: 0x99babf1dda091077,
    pdata: 0xae0fc0c,
    end: 0x446a281,
};

pub const CLEAR_FOCUS_BINDING: Binding = Binding {
    native: Native::ClearFocus,
    entry: 0x445c750,
    argc: 0,
    prefix: b"\x56\x48\x83\xec\x20\x83\x79\x10\x00\x78\x21",
    id_offset: 0x31,
    id: 0x1b6c104179335083,
    pdata: 0xae0e04c,
    end: 0x445c78e,
};

pub const FREEZE_ENTITY_POSITION_BINDING: Binding = Binding {
    native: Native::FreezeEntityPosition,
    entry: 0x3c08a00,
    argc: 3,
    prefix: b"\x56\x57\x48\x83\xec\x38\x83\x79\x10\x00\x48\x89\xce\x78\x39",
    id_offset: 0x4d,
    id: 0x294e68ab82610485,
    pdata: 0xadb9b78,
    end: 0x3c08a5a,
};

pub const GET_FRAME_TIME_BINDING: Binding = Binding {
    native: Native::GetFrameTime,
    entry: 0x3e85740,
    argc: 0,
    prefix: b"\x56\x48\x83\xec\x20\x83\x79\x10\x00\x48\x89\xce\x78\x1e",
    id_offset: 0x31,
    id: 0xeb31c3c7a18dfdd6,
    pdata: 0xadd1cf8,
    end: 0x3e8577e,
};

pub const GET_GAME_TIMER_BINDING: Binding = Binding {
    native: Native::GetGameTimer,
    entry: 0x3e85810,
    argc: 0,
    prefix: b"\x56\x48\x83\xec\x20\x83\x79\x10\x00\x48\x89\xce\x78\x14",
    id_offset: 0x27,
    id: 0x582c0998b0981713,
    pdata: 0xadd1d1c,
    end: 0x3e85844,
};

/// Returns the verified 1.0.2.1 handler signature for `native`.
pub fn binding(native: Native) -> Option<&'static Binding> {
    match native {
        Native::PlayerPedId => Some(&PLAYER_PED_BINDING),
        Native::CreateCameraWithParams => Some(&CREATE_CAMERA_WITH_PARAMS_BINDING),
        Native::DestroyCam => Some(&DESTROY_CAM_BINDING),
        Native::SetCamActive => Some(&SET_CAM_ACTIVE_BINDING),
        Native::SetCamCoord => Some(&SET_CAM_COORD_BINDING),
        Native::SetCamRot => Some(&SET_CAM_ROT_BINDING),
        Native::RenderScriptCams => Some(&RENDER_SCRIPT_CAMS_BINDING),
        Native::DoesCamExist => Some(&DOES_CAM_EXIST_BINDING),
        Native::IsCamRendering => Some(&IS_CAM_RENDERING_BINDING),
        Native::IsScreenFadedIn => Some(&IS_SCREEN_FADED_IN_BINDING),
        Native::SetClockTime => Some(&SET_CLOCK_TIME_BINDING),
        Native::PauseClock => Some(&PAUSE_CLOCK_BINDING),
        Native::SetWeatherType => Some(&SET_WEATHER_TYPE_BINDING),
        Native::SetWeatherTypeFrozen => Some(&SET_WEATHER_TYPE_FROZEN_BINDING),
        Native::SetFocusPosAndVel => Some(&SET_FOCUS_POS_AND_VEL_BINDING),
        Native::ClearFocus => Some(&CLEAR_FOCUS_BINDING),
        Native::FreezeEntityPosition => Some(&FREEZE_ENTITY_POSITION_BINDING),
        Native::GetFrameTime => Some(&GET_FRAME_TIME_BINDING),
        Native::GetGameTimer => Some(&GET_GAME_TIMER_BINDING),
    }
}

/// Counts how many entries in [`ALL`] carry populated 1.0.2.1 metadata.
pub fn populated_count() -> usize {
    ALL.iter().filter(|&&n| binding(n).is_some()).count()
}

/// Summary of verifying all benchmark native signatures against an image.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VerifyReport {
    pub verified: Vec<Native>,
    pub mismatched: Vec<Native>,
    pub unpopulated: Vec<Native>,
}

impl VerifyReport {
    pub fn is_complete(&self) -> bool {
        self.mismatched.is_empty() && self.unpopulated.is_empty() && self.verified.len() == ALL.len()
    }
}

pub fn verify_all(mut holds: impl FnMut(usize, &[u8]) -> bool) -> VerifyReport {
    let mut report = VerifyReport::default();
    for &native in ALL {
        match binding(native) {
            Some(b) if b.matches(&mut holds) => report.verified.push(native),
            Some(_) => report.mismatched.push(native),
            None => report.unpopulated.push(native),
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_holds(binding: &Binding, entry_override: Option<u8>, id_override: Option<u64>, pdata_override: Option<u32>) -> impl FnMut(usize, &[u8]) -> bool + '_ {
        move |addr, expected| {
            if addr == binding.entry {
                let mut bytes = binding.prefix.to_vec();
                if let Some(b) = entry_override {
                    bytes[0] = b;
                }
                bytes.as_slice() == expected
            } else if addr == binding.entry + binding.id_offset - 2 {
                expected == [0x48, 0xb9]
            } else if addr == binding.entry + binding.id_offset {
                let id = id_override.unwrap_or(binding.id);
                id.to_le_bytes().as_slice() == expected
            } else if addr == binding.pdata {
                let begin = pdata_override.unwrap_or(binding.entry as u32);
                begin.to_le_bytes().as_slice() == expected
            } else if addr == binding.pdata + 4 {
                binding.end.to_le_bytes().as_slice() == expected
            } else {
                false
            }
        }
    }

    #[test]
    fn binding_matches_only_exact_prologue_id_and_pdata() {
        assert!(PLAYER_PED_BINDING.matches(fake_holds(&PLAYER_PED_BINDING, None, None, None)));
        assert!(!PLAYER_PED_BINDING.matches(fake_holds(&PLAYER_PED_BINDING, Some(0x90), None, None)));
        assert!(!PLAYER_PED_BINDING.matches(fake_holds(&PLAYER_PED_BINDING, None, Some(0x1234), None)));
        assert!(!PLAYER_PED_BINDING.matches(fake_holds(&PLAYER_PED_BINDING, None, None, Some(0xdeadbeef))));
    }

    #[test]
    fn all_19_bindings_are_populated_and_well_formed() {
        let mut ids = std::collections::BTreeSet::new();
        let mut entries = std::collections::BTreeSet::new();
        let mut pdatas = std::collections::BTreeSet::new();
        assert_eq!(ALL.len(), 19);
        assert_eq!(populated_count(), ALL.len());
        for &native in ALL {
            let b = binding(native).expect("binding populated");
            assert_eq!(b.native, native);
            assert!(b.entry > 0 && b.end > b.entry as u32);
            assert!(b.id_offset >= b.prefix.len() + 2);
            assert!(b.entry + b.id_offset + 8 <= b.end as usize);
            assert!(b.pdata > 0 && b.pdata % 4 == 0);
            assert!(b.argc <= 9);
            assert!(ids.insert(b.id), "duplicate native id for {native:?}");
            assert!(entries.insert(b.entry), "duplicate entry for {native:?}");
            assert!(pdatas.insert(b.pdata), "duplicate pdata for {native:?}");
            assert!(b.matches(fake_holds(b, None, None, None)));
        }
        assert!(PLAYER_PED_BINDING.prefix.starts_with(PLAYER_PED_DISPLACED));
        for helper in [GET_FRAME_COUNT_BINDING, GET_ID_OF_THIS_THREAD_BINDING] {
            assert!(helper.entry > 0 && helper.end > helper.entry as u32);
            assert!(helper.id_offset >= helper.prefix.len() + 2);
            assert!(helper.entry + helper.id_offset + 8 <= helper.end as usize);
            assert!(helper.matches(fake_holds(&helper, None, None, None)));
            assert!(ids.insert(helper.id), "duplicate helper id");
            assert!(entries.insert(helper.entry), "duplicate helper entry");
        }
    }

    #[test]
    fn verify_all_accepts_complete_image_and_rejects_mismatch() {
        let all_bindings: Vec<&Binding> = ALL.iter().filter_map(|&n| binding(n)).collect();
        let complete = verify_all(|addr, expected| {
            all_bindings.iter().any(|b| {
                if addr == b.entry {
                    b.prefix == expected
                } else if addr == b.entry + b.id_offset - 2 {
                    expected == [0x48, 0xb9]
                } else if addr == b.entry + b.id_offset {
                    b.id.to_le_bytes().as_slice() == expected
                } else if addr == b.pdata {
                    (b.entry as u32).to_le_bytes().as_slice() == expected
                } else if addr == b.pdata + 4 {
                    b.end.to_le_bytes().as_slice() == expected
                } else {
                    false
                }
            })
        });
        assert!(complete.is_complete());
        assert_eq!(complete.verified.len(), ALL.len());

        let partial = verify_all(fake_holds(&PLAYER_PED_BINDING, None, None, None));
        assert_eq!(partial.verified, vec![Native::PlayerPedId]);
        assert_eq!(partial.mismatched.len(), ALL.len() - 1);
        assert!(partial.unpopulated.is_empty());
        assert!(!partial.is_complete());
    }
}
