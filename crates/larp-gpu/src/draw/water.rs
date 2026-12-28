//! Full-resolution water resolve ExecuteIndirect (`9a33a94e28209a2f`) `-64B`
//! redirect (Astra Gate #4B).
//!
//! The title passes the half-size dispatch record (+64) even when only the
//! full-size dispatch record (+0) has been populated for equal full-res
//! traced SRV (@104) and written UAV (@128) extents. This module validates the
//! exact shader, signature/root layout, placed texture views, original title
//! allocation AND host shadow bounds, and large-grid split requirements.

use super::*;

const RESOLVE: &str = "9a33a94e28209a2f";
const RECORD_DISTANCE: u64 = 64;

type Extent = (u64, u32);

pub(super) struct FullRecord {
    pub address: u64,
    pub needs_split: bool,
    pub split_supported: bool,
}

/// Computes `4 * T` where `T = ceil(width / 16) * ceil(height / 16)` (four 8x8
/// groups per active 16x16 tile).
pub(super) fn grid_groups((width, height): Extent) -> u64 {
    let tiles = width
        .div_ceil(16)
        .saturating_mul(u64::from(height.div_ceil(16)));
    tiles.saturating_mul(4)
}

/// True when `T >= 16_384` (i.e. `4 * T > 65_535`, exceeding the D3D12 per-axis
/// dispatch limit `PART`).
pub(super) fn needs_split(extent: Extent) -> bool {
    grid_groups(extent) > u64::from(crate::indirect::PART)
}

/// True when the grid's maximum group count fits within `SPLIT * PART`
/// (`4 * 65_535 = 262_140`).
pub(super) fn split_supported(extent: Extent) -> bool {
    grid_groups(extent) <= u64::from(crate::indirect::SPLIT) * u64::from(crate::indirect::PART)
}

type Layout = (Extent, Extent, bool);

fn first_layout(seen: &[std::sync::OnceLock<Layout>], layout: Layout) -> bool {
    for slot in seen {
        let mut first = false;
        let saved = slot.get_or_init(|| {
            first = true;
            layout
        });
        if *saved == layout {
            return first;
        }
    }
    false
}

/// Validates that both `[A, A + L)` and `[R, R + L)` (`R = A - 64`) lie inside
/// the SAME original title allocation `[buffer_start, buffer_end)` AND inside
/// the SAME host shadow `[shadow_start, shadow_start + shadow_bytes)`, with
/// dword-aligned resource offsets and stride `L >= 12` (`L % 4 == 0`).
pub(super) fn full_record(
    records: &crate::indirect::Records,
    (shadow_start, shadow_bytes): (u64, u64),
    traced: Extent,
    written: Extent,
) -> Option<u64> {
    if traced != written
        || traced.0 == 0
        || traced.1 == 0
        || records.bytes < 12
        || !records.bytes.is_multiple_of(4)
    {
        return None;
    }
    let a = records.address;
    let len = records.bytes;
    let a_end = a.checked_add(len)?;
    // Validate `[A, A + L)` inside the original title allocation.
    let title_off_a = a.checked_sub(records.buffer_start)?;
    if !title_off_a.is_multiple_of(4) || a_end > records.buffer_end {
        return None;
    }
    // Compute `R = A - 64` and validate `[R, R + L)` inside the SAME original
    // title allocation (no cross-allocation redirect even if shadow is wider).
    let r = a.checked_sub(RECORD_DISTANCE)?;
    let r_end = r.checked_add(len)?;
    let title_off_r = r.checked_sub(records.buffer_start)?;
    if !title_off_r.is_multiple_of(4) || r_end > records.buffer_end {
        return None;
    }
    // Validate BOTH `[A, A + L)` and `[R, R + L)` inside the host shadow with
    // dword-aligned shadow offsets.
    let shadow_end = shadow_start.checked_add(shadow_bytes)?;
    let shadow_off_a = a.checked_sub(shadow_start)?;
    let shadow_off_r = r.checked_sub(shadow_start)?;
    if !shadow_off_a.is_multiple_of(4)
        || !shadow_off_r.is_multiple_of(4)
        || a_end > shadow_end
        || r_end > shadow_end
    {
        return None;
    }
    Some(r)
}

/// Requires `offset_dwords` to land on an exact, complete descriptor slot in `heap`.
fn view_handle(heap: &crate::descriptor::Heap, table: u64, offset_dwords: u32) -> Option<u64> {
    let handle = table.checked_add(u64::from(offset_dwords) * 4)?;
    (heap.handle(heap.index(handle)?)? == handle).then_some(handle)
}

impl State {
    pub(super) fn water_arguments(
        &self,
        pipeline: &HostPipeline,
        records: &crate::indirect::Records,
        shadow_span: (u64, u64),
    ) -> Option<FullRecord> {
        let stage = pipeline.stages.first()?;
        if !stage.shader.hash.eq_ignore_ascii_case(RESOLVE) {
            return None;
        }
        let &Root::Table(table) = self.roots_ref(true).get(1)? else {
            return None;
        };
        let heap = self.heap_of(table)?;
        if heap.samplers() {
            return None;
        }
        let extent = |offset: u32, kind| -> Option<Extent> {
            if !stage.translated().used.iter().any(|u| {
                u.root == RootType::Table
                    && u.slot == 1
                    && u.kind == kind
                    && u.table_offset_dwords == offset
            }) {
                return None;
            }
            let handle = view_handle(heap, table, offset)?;
            let view = crate::descriptor::view(handle)?;
            let view = crate::descriptor::host::placed_texture(&view).unwrap_or(view);
            // SRV MostDetailedMip is at d[4]; UAV MipSlice is at d[2].
            let (resource, mip) = match (kind, view) {
                (ResourceType::Srv, View::Shader(r, None))
                | (ResourceType::Uav, View::Unordered(r, _, None)) => (r, 0),
                (ResourceType::Srv, View::Shader(r, Some(d)))
                    if d[1] == D3D12_SRV_DIMENSION_TEXTURE2D.0 as u32 =>
                {
                    (r, d[4])
                }
                (ResourceType::Uav, View::Unordered(r, _, Some(d)))
                    if d[1] == D3D12_UAV_DIMENSION_TEXTURE2D.0 as u32 =>
                {
                    (r, d[2])
                }
                _ => return None,
            };
            let copy = crate::resource::host_copy(resource as This)?;
            // SAFETY: the shared host copy retains the texture for this call.
            let desc = unsafe { copy.texture.GetDesc() };
            // Astra Gate #4B: require non-array, non-MSAA Texture2D with valid mip.
            if desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
                || desc.DepthOrArraySize != 1
                || desc.SampleDesc.Count != 1
                || mip >= u32::from(desc.MipLevels)
            {
                return None;
            }
            Some((
                desc.Width.checked_shr(mip)?.max(1),
                desc.Height.checked_shr(mip)?.max(1),
            ))
        };
        let traced = extent(104, ResourceType::Srv)?;
        let written = extent(128, ResourceType::Uav)?;
        let record = full_record(records, shadow_span, traced, written);
        static SEEN: [std::sync::OnceLock<Layout>; 16] =
            [const { std::sync::OnceLock::new() }; 16];
        if first_layout(&SEEN, (traced, written, record.is_some())) {
            let ray_ids = extent(48, ResourceType::Srv);
            let packed_output = extent(144, ResourceType::Uav);
            tracing::info!(
                ?traced,
                ?written,
                full_record = record.is_some(),
                split_grid = record.is_some() && needs_split(written),
                ?ray_ids,
                ?packed_output,
                "water reflections: temporal resolve"
            );
        }
        record.map(|address| FullRecord {
            address,
            needs_split: needs_split(written),
            split_supported: split_supported(written),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_resolve_tile_split_boundary_16383_vs_16384_and_quarters() {
        let part = crate::indirect::PART;
        // 127 * 129 = 16,383 tiles -> 4 * 16,383 = 65,532 <= 65,535 (no split).
        assert!(!needs_split((127 * 16, 129 * 16)));
        assert!(split_supported((127 * 16, 129 * 16)));
        // 128 * 128 = 16,384 tiles -> 4 * 16,384 = 65,536 > 65,535 (must split).
        assert!(needs_split((2048, 2048)));
        assert!(split_supported((2048, 2048)));
        assert!(!needs_split((1920, 1080)));
        assert!(needs_split((3840, 2160)));
        assert!(split_supported((3840, 2160)));
        // 4 * 65,536 = 262,144 > 4 * 65,535 = 262,140 -> exceeds split capacity.
        assert!(needs_split((4096, 4096)));
        assert!(!split_supported((4096, 4096)));

        for tiles in [16_383u32, 16_384, 240 * 135, 240 * 136] {
            let groups = tiles * 4;
            assert!(groups <= crate::indirect::SPLIT * part);
            let mut seen = vec![0u8; tiles as usize];
            for base in (0..groups).step_by(part as usize) {
                for local in 0..part.min(groups - base) {
                    let group = local + base;
                    let mask = &mut seen[(group >> 2) as usize];
                    let quarter = 1 << (group & 3);
                    assert_eq!(*mask & quarter, 0);
                    *mask |= quarter;
                }
            }
            assert!(seen.iter().all(|&mask| mask == 0xf));
        }
    }

    #[test]
    fn water_views_require_complete_slots_in_the_bound_heap() {
        let heap = crate::descriptor::test_view_heap();
        let table = heap.end() - 32 - 144 * 4;
        for offset in [48, 104, 128, 144] {
            assert_eq!(
                view_handle(&heap, table, offset),
                Some(table + u64::from(offset) * 4)
            );
        }
        assert!(heap.index(heap.end() - 4).is_some());
        assert_eq!(view_handle(&heap, table + 28, 144), None);
        assert_eq!(view_handle(&heap, table + 32, 144), None);
        assert_eq!(view_handle(&heap, u64::MAX - 3, 104), None);
    }

    #[test]
    fn water_record_offsets_tail_overflow_and_cross_allocation_shadow_rejection() {
        let full = (1920, 1080);
        let mk = |address, bytes, buffer_start, buffer_end| crate::indirect::Records {
            buffer_start,
            buffer_end,
            address,
            bytes,
            counter: None,
        };
        // Offsets 0, 60, 64, 65, 84, 88 inside a 96-byte title buffer at 4096.
        let at_off = |offset: u64, traced| {
            full_record(&mk(4096 + offset, 12, 4096, 4096 + 96), (4096, 96), traced, full)
        };
        assert_eq!(at_off(0, full), None, "offset 0 underflows title buffer");
        assert_eq!(at_off(60, full), None, "offset 60 underflows title buffer");
        assert_eq!(at_off(64, full), Some(4096), "offset 64 redirects to +0");
        assert_eq!(at_off(65, full), None, "unaligned offset rejected");
        assert_eq!(at_off(84, full), Some(4116), "offset 84 + 12 == 96 fits");
        assert_eq!(at_off(88, full), None, "offset 88 + 12 == 100 tail overflow rejected");

        // Half-resolution mismatch leaves original record untouched.
        for traced in [(960, 540), (960, 1080), (1920, 540)] {
            assert_eq!(at_off(64, traced), None);
        }

        // Cross-allocation shadow rejection (Astra Gate #4B):
        // Shadow covers [4096, 4096+96), but title allocation starts at 4160
        // (title offset 0). Redirecting to 4096 would cross into a preceding
        // title allocation sharing the shadow and MUST be rejected.
        assert_eq!(
            full_record(&mk(4160, 12, 4160, 4160 + 32), (4096, 96), full, full),
            None
        );

        // Tail overflow against title allocation even when shadow is larger.
        assert_eq!(
            full_record(&mk(4096 + 64, 12, 4096, 4096 + 72), (4096, 256), full, full),
            None
        );

        // Non-dword stride or too-small stride or zero extents rejected.
        assert_eq!(full_record(&mk(4160, 8, 4096, 4192), (4096, 96), full, full), None);
        assert_eq!(full_record(&mk(4160, 14, 4096, 4192), (4096, 96), full, full), None);
        assert_eq!(full_record(&mk(4160, 12, 4096, 4192), (4096, 96), (0, 0), (0, 0)), None);
        assert_eq!(
            full_record(&mk(u64::MAX - 3, 12, 0, u64::MAX), (0, u64::MAX), full, full),
            None
        );
    }
}
