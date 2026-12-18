//! Signature-checked native allowlist for the opt-in automated benchmark
//! runner (`LARP_BENCH_ROUTE`).
//!
//! Uses the exact x86-64 prologue + `mov rcx, <id>` immediate + `.pdata`
//! verification layout from `larc-linux`'s reviewed 1.0.2.1 script allowlist.
//!
//! Only `Native::PlayerPedId` carries verified 1.0.2.1 bytes here (sourced
//! from the local read-only `ref-larc-linux` snapshot). The remaining 18
//! camera/fade/clock/weather/focus/freeze/timing slots intentionally return
//! `None` until verified 1.0.2.1 RVAs, prologue bytes, and `.pdata` records
//! are supplied (both upstream GitHub repos were unavailable: `larc-linux`
//! returned 404 and `larp-frontier` returned 403 DMCA takedown). Never guess
//! or fabricate executable offsets.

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

/// Returns the verified 1.0.2.1 handler signature for `native`, or `None`
/// when its verified RVAs/prologue/`.pdata` bytes have not been populated.
pub fn binding(native: Native) -> Option<&'static Binding> {
    match native {
        Native::PlayerPedId => Some(&PLAYER_PED_BINDING),
        _ => None,
    }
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
    fn unpopulated_camera_natives_never_report_complete() {
        let report = verify_all(fake_holds(&PLAYER_PED_BINDING, None, None, None));
        assert_eq!(report.verified, vec![Native::PlayerPedId]);
        assert!(report.mismatched.is_empty());
        assert_eq!(report.unpopulated.len(), ALL.len() - 1);
        assert!(!report.is_complete());
    }
}
