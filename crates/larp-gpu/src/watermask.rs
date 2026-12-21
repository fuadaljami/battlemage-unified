//! DLSS #270: use the title's existing reactive mask to bias transparent
//! surfaces toward the current frame. Adapted from ref-dilih.
//! No extra mask pass or readback. The dispatch has no nonzero-pixel
//! count, so a populated texture with zero texels gives zero bias in NGX.

use crate::{ffx, host::HostList, object::This};
use windows::Win32::Graphics::Direct3D12::ID3D12Resource;
use windows::core::Interface;

const BIAS_MASK: &std::ffi::CStr = c"DLSS.Input.Bias.Current.Color.Mask";
const READ: u32 = 0x40; // NON_PIXEL_SHADER_RESOURCE

/// One evaluation owns its parameter until the map is cleared. The list
/// separately keeps the COM object through GPU completion.
pub(crate) struct Bias<T = ID3D12Resource> {
    title: This,
    _keep: T,
    moved: Option<(u32, u32)>,
}

fn plan(state: u32) -> Option<(u32, u32)> {
    (state & ffx::STATE_COMPUTE_READ == 0).then(|| (crate::fsr::legacy_state(state), READ))
}

fn select<T>(
    render: [u32; 2],
    masks: [ffx::Resource; 2],
    mut resolve: impl FnMut(This) -> Option<T>,
) -> Option<Bias<T>> {
    if render.contains(&0) {
        return None;
    }
    // Reactive first, composition only if there is no usable reactive mask.
    masks.into_iter().find_map(|mask| {
        let title = mask.resource as This;
        if title.is_null() || mask.description.width < render[0] || mask.description.height < render[1] {
            return None;
        }
        Some(Bias { title, _keep: resolve(title)?, moved: plan(mask.state) })
    })
}

pub(crate) fn bias(list: &HostList, render: [u32; 2], masks: [ffx::Resource; 2]) -> Option<Bias> {
    select(render, masks, |title| {
        let host = crate::dlss::input_resource(list, title)?;
        list.keep(host);
        Some(host.clone())
    })
}

impl Bias {
    pub(crate) fn before(&self, list: &HostList) {
        if let Some((from, to)) = self.moved {
            crate::barriers::title_transition(list, self.title as usize, u32::MAX, from, to);
        }
    }

    pub(crate) fn after(&self, list: &HostList) {
        if let Some((from, to)) = self.moved {
            crate::barriers::title_transition(list, self.title as usize, u32::MAX, to, from);
        }
    }

    pub(crate) fn bind(&self, map: crate::dlss::Map) {
        map.set_resource(BIAS_MASK, self._keep.as_raw());
    }

    pub(crate) fn clear(&self, map: crate::dlss::Map) {
        map.set_resource(BIAS_MASK, std::ptr::null_mut());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn mask(id: usize) -> ffx::Resource {
        let mut m = ffx::Resource::NONE;
        m.resource = id as *mut _;
        m.description.width = 64;
        m.description.height = 32;
        m.state = ffx::STATE_UNORDERED_ACCESS;
        m
    }

    #[test]
    fn dummy_reactive_falls_back_only_to_full_size_composition() {
        let mut dummy = mask(1);
        dummy.description.width = 1;
        dummy.description.height = 1;
        assert_eq!(select([64, 32], [dummy, mask(2)], Some).unwrap().title as usize, 2);
        assert!(select([64, 32], [dummy, dummy], Some).is_none());
    }

    #[test]
    fn inactive_or_empty_masks_never_resolve() {
        let mut empty = mask(1);
        empty.description.width = 0;
        for (render, masks) in [
            ([0, 32], [mask(1), mask(2)]),
            ([64, 32], [mask(0), empty]),
        ] {
            assert!(select::<()>(render, masks, |_| unreachable!()).is_none());
        }
    }

    #[test]
    fn reactive_pin_lasts_through_evaluation_and_skips_composition() {
        let copy = Arc::new(());
        let weak = Arc::downgrade(&copy);
        let bias = select([64, 32], [mask(1), mask(2)], |title| {
            assert_eq!(title as usize, 1);
            Some(copy.clone())
        }).unwrap();
        drop(copy);
        assert!(weak.upgrade().is_some());
        assert_eq!(bias.moved, Some((8, READ)));
        drop(bias);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn composition_fallback_already_readable_needs_no_barriers() {
        let mut composition = mask(2);
        composition.state = ffx::STATE_PIXEL_COMPUTE_READ;
        let bias = select([64, 32], [mask(1), composition], |t| (t as usize == 2).then_some(())).unwrap();
        assert_eq!(bias.title as usize, 2);
        assert_eq!(bias.moved, None);
        assert_eq!(plan(1 << 8), Some((4, READ)));
    }
}
