//! Run after building larp with the local B580 VSH1 cache available:
//! cargo test -p larp-gpu native_matmul_parity -- --ignored --nocapture
use super::*;
use larp_shader::emit::host::Host;
use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::Interface;

// Cache key and independent BLAKE3 of the original DXBC payload, in MATMUL order.
const BASELINES: [(&str, &str); 3] = [
    (
        "a8428cd370bb737d88c9494a75f643756d205b8a8bf3891969895c3302414bf0",
        "e0e03313005cb9aafc83db1882866234ef7a614454487d8e18e07bc432f97133",
    ),
    (
        "a726b074502988add2a67c9afbc1c34b8ce7d1338cdda6cfa07ea2f90805afcf",
        "191ef7a226a548ca4c25af110501229950ca45873b36aa68358d6d3a3a8c85d3",
    ),
    (
        "abd81c9b6d055c7e73439c0d8e0ab5dc731a2c7a02993298d8670828030942bd",
        "a0e39cd03726494fbc417d71321a396cd70d9f1806fe31ed05ddfc45be5644e5",
    ),
];

fn baseline(i: usize) -> Vec<u8> {
    let (key, expected) = BASELINES[i];
    let data = [r"D:\Runners\larp-v03-m0-test", r"D:\Runners\test-v0.5"]
        .into_iter()
        .find_map(|run| {
            std::fs::read(
                Path::new(run)
                    .join("cache/shaders")
                    .join(&key[..2])
                    .join(&key[2..]),
            )
            .ok()
        })
        .expect("missing audited VSH1 cache entry");
    assert_eq!(&data[..8], b"VSH1\x07\0\0\0");
    let size = u32::from_le_bytes(data[8..12].try_into().unwrap()) as usize;
    let dxil = &data[12..12 + size];
    assert_eq!(blake3::hash(dxil).to_hex().as_str(), expected);
    dxil.to_vec()
}

fn buffer(device: &ID3D12Device, heap: D3D12_HEAP_TYPE, bytes: u64) -> ID3D12Resource {
    let mut resource = None;
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: bytes,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: if heap == D3D12_HEAP_TYPE_DEFAULT {
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS
        } else {
            D3D12_RESOURCE_FLAG_NONE
        },
        ..Default::default()
    };
    let initial = if heap == D3D12_HEAP_TYPE_UPLOAD {
        D3D12_RESOURCE_STATE_GENERIC_READ
    } else if heap == D3D12_HEAP_TYPE_READBACK {
        D3D12_RESOURCE_STATE_COPY_DEST
    } else {
        D3D12_RESOURCE_STATE_COMMON
    };
    // SAFETY: all descriptors and the output pointer live through creation.
    unsafe {
        device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES {
                    Type: heap,
                    ..Default::default()
                },
                D3D12_HEAP_FLAG_NONE,
                &desc,
                initial,
                None,
                &mut resource,
            )
            .unwrap();
    }
    resource.unwrap()
}

struct Runner {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    heap: ID3D12DescriptorHeap,
    samplers: ID3D12DescriptorHeap,
    root: ID3D12RootSignature,
}

struct Case {
    dims: [u32; 4],
    data: Vec<u16>,
    ranges: [(usize, usize); 3],
}

impl Case {
    fn new([m, k, n, split]: [u32; 4], pattern: &str) -> Self {
        let mut data = Vec::new();
        let mut seed = 0x1abc_4321u32;
        let ranges = std::array::from_fn(|i| {
            let start = data.len();
            let count = [m * k, k * n, m * n][i] as usize;
            // A, B, C each get distinct base offsets and guard words at both ends.
            data.resize(start + (i + 1) * 8, 0x55aa);
            for j in 0..count {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let sample = |values: &[u16]| values[(seed >> 16) as usize % values.len()];
                data.push(match pattern {
                    "zeros" => sample(&[0, 0x8000]),
                    "denorm" => match i {
                        0 => sample(&[1, 0x8001, 0x3ff, 0x83ff]),
                        1 => sample(&[0x3c00, 0xbc00, 0x4000]),
                        _ => 0x8000,
                    },
                    "special" => sample(&[
                        0x7bff, 0xfbff, 0x7c00, 0xfc00, 0x7e55, 0x7d01, 0xfe02, 0, 0x3c00,
                    ]),
                    "large" => sample(&[0x7bff, 0xfbff, 0x4000, 0x4800, 0x3800]),
                    "ties" => match i {
                        0 => {
                            if j % 4 == 0 {
                                0x1000
                            } else {
                                0
                            }
                        }
                        1 => 0x3c00,
                        _ => 0x3c01,
                    },
                    _ => ((seed >> 16) as u16 & 0x83ff) | (((seed % 10 + 6) as u16) << 10),
                });
            }
            data.resize(data.len().next_multiple_of(8) + 8, 0x55aa);
            (start, data.len() - start)
        });
        Self {
            dims: [m, k, n, split],
            data,
            ranges,
        }
    }
}

impl Runner {
    fn dispatch(&self, pso: &ID3D12PipelineState, i: usize, case: &Case, tagged: bool) -> Vec<u16> {
        let device = &self.device;
        let bytes = (case.data.len() * 2) as u64;
        let upload = buffer(device, D3D12_HEAP_TYPE_UPLOAD, bytes + 64);
        let gpu = buffer(device, D3D12_HEAP_TYPE_DEFAULT, bytes);
        let readback = buffer(device, D3D12_HEAP_TYPE_READBACK, bytes);
        let [m, k, n, split] = case.dims;
        let tile = if i == 2 { 64 } else { 32 };
        let scalar = i == 0;
        let mut table = [0u32; 16];
        table[4..7].copy_from_slice(if scalar { &[0, 1, 2] } else { &[1, 2, 0] });
        table[7] = if tagged { 0x8000_0002 } else { 3 };
        table[8..].copy_from_slice(&[3, 1, 2, 0, m, k, n, split]);

        // SAFETY: disjoint typed views and the root table are in bounds.
        // Every resource and descriptor stays alive until the fence completes.
        unsafe {
            let mut p = std::ptr::null_mut();
            upload
                .Map(0, Some(&D3D12_RANGE::default()), Some(&mut p))
                .unwrap();
            p.cast::<[u32; 16]>().write(table);
            std::ptr::copy_nonoverlapping(
                case.data.as_ptr(),
                p.byte_add(64).cast(),
                case.data.len(),
            );
            upload.Unmap(0, None);
            let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
            let stride = device.GetDescriptorHandleIncrementSize(kind) as usize;
            let slot = |index| D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: self.heap.GetCPUDescriptorHandleForHeapStart().ptr + index * stride,
            };
            let lanes = if scalar { 1 } else { 4 };
            for (index, (start, len)) in case.ranges.into_iter().enumerate() {
                let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                    Format: matmul_format(MATMUL[i].0),
                    ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                    Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_UAV {
                            FirstElement: (start / lanes) as u64,
                            NumElements: (len / lanes) as u32,
                            ..Default::default()
                        },
                    },
                };
                device.CreateUnorderedAccessView(&gpu, None, Some(&desc), slot(index));
            }
            let constants = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_SRV {
                        FirstElement: if tagged { 0 } else { 8 },
                        NumElements: if tagged { 16 } else { 8 },
                        Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                        ..Default::default()
                    },
                },
            };
            device.CreateShaderResourceView(
                &upload,
                Some(&constants),
                slot(if tagged { 606783 } else { 3 }),
            );
            let ty = D3D12_COMMAND_LIST_TYPE_DIRECT;
            let alloc: ID3D12CommandAllocator = device.CreateCommandAllocator(ty).unwrap();
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, ty, &alloc, pso).unwrap();
            list.CopyBufferRegion(&gpu, 0, &upload, 64, bytes);
            list.ResourceBarrier(&[crate::host::transition(
                &gpu,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            )]);
            list.SetDescriptorHeaps(&[Some(self.heap.clone()), Some(self.samplers.clone())]);
            list.SetComputeRootSignature(&self.root);
            let ud = [0u32, 0, 0, 0, 128, 0, 0, 0];
            list.SetComputeRoot32BitConstants(0, 8, ud.as_ptr().cast(), 0);
            list.SetComputeRootShaderResourceView(1, upload.GetGPUVirtualAddress());
            list.Dispatch(m.div_ceil(tile), n.div_ceil(tile), 1);
            list.ResourceBarrier(&[crate::host::transition(
                &gpu,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            list.CopyBufferRegion(&readback, 0, &gpu, 0, bytes);
            list.Close().unwrap();
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            self.queue
                .ExecuteCommandLists(&[Some(list.cast().unwrap())]);
            self.queue.Signal(&fence, 1).unwrap();
            let event = CreateEventW(None, false, false, None).unwrap();
            fence.SetEventOnCompletion(1, event).unwrap();
            let waited = WaitForSingleObject(event, 10000);
            CloseHandle(event).unwrap();
            assert_eq!(waited, WAIT_OBJECT_0);
            device.GetDeviceRemovedReason().unwrap();
            readback.Map(0, None, Some(&mut p)).unwrap();
            let result = std::slice::from_raw_parts(p.cast::<u16>(), case.data.len()).to_vec();
            readback.Unmap(0, Some(&D3D12_RANGE::default()));
            result
        }
    }
}

#[test]
#[ignore = "requires native D3D12 hardware, packaged DXIL and the audited B580 VSH1 cache"]
fn native_matmul_parity() {
    let host = Host::new().unwrap();
    assert!(host.native_16bit());
    let device = &host.device;
    let root = host
        .root_signature_for(&[(&matmul_host(), D3D12_SHADER_VISIBILITY_ALL)])
        .unwrap();
    // SAFETY: query the device's actual adapter and create objects from live descriptors.
    let runner = unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).unwrap();
        let adapter: IDXGIAdapter1 = factory.EnumAdapterByLuid(device.GetAdapterLuid()).unwrap();
        let desc = adapter.GetDesc1().unwrap();
        assert_eq!(desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32, 0);
        eprintln!(
            "Adapter {}",
            String::from_utf16_lossy(&desc.Description).trim_end_matches('\0')
        );
        Runner {
            device: device.clone(),
            root,
            queue: device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC::default())
                .unwrap(),
            samplers: device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER,
                    NumDescriptors: 1,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .unwrap(),
            heap: device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 606784,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .unwrap(),
        }
    };
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/shader-replace");
    for (i, (hash, builds)) in MATMUL.into_iter().enumerate() {
        assert!(typed_matmul_supported(device, hash));
        let original = host
            .compute_pipeline_with(&runner.root, &baseline(i))
            .unwrap();
        let replacements = ["", "heap-2097152"].map(|sub| {
            let (_, file) = load(&folder.join(sub).join(format!("{hash}.compute.dxil"))).unwrap();
            assert!(!file.digest_set);
            assert_eq!(
                blake3::hash(&file.bytes).to_hex().as_str(),
                builds[usize::from(!sub.is_empty())]
            );
            assert!(
                file.bindings
                    .iter()
                    .all(|b| declared(&matmul_host(), b, b.lower))
            );
            host.compute_pipeline_with(&runner.root, &file.bytes)
                .unwrap()
        });
        let mut cases = vec![
            ([96, 256, 128, 0], "random"),
            ([67, 76, 68, 0], "random"),
            ([37, 300, 36, 0], "random"),
            ([37, 300, 36, 1], "random"),
            ([4, 4, 4, 1], "zeros"),
            ([1, 0, 4, 0], "zeros"),
            ([7, 8, 12, 0], "zeros"),
            ([9, 4, 8, 0], "ties"),
            ([17, 20, 36, 0], "denorm"),
            ([3, 4, 8, 0], "large"),
            ([13, 8, 12, 0], "special"),
            ([35, 68, 40, 0], "special"),
            ([32, 32, 32, 0], "random"),
            ([64, 64, 64, 0], "random"),
        ];
        if i == 0 {
            cases.extend([
                ([1, 1, 1, 0], "random"),
                ([33, 35, 37, 0], "random"),
                ([7, 34, 6, 0], "random"),
                ([9, 257, 7, 1], "random"),
            ]);
        }
        let mut words = 0;
        for &(dims, pattern) in &cases {
            let case = Case::new(dims, pattern);
            let tagged = pattern == "denorm";
            let expected = runner.dispatch(&original, i, &case, tagged);
            let first = case.ranges[2].0 + 24;
            let end = first + (dims[0] * dims[2]) as usize;
            assert_eq!(&expected[..first], &case.data[..first]);
            assert_eq!(&expected[end..], &case.data[end..]);
            if pattern == "random" {
                assert_ne!(&expected[first..end], &case.data[first..end]);
            }
            for (wide, pso) in replacements.iter().enumerate() {
                // The cached translation has the portable heap view baked in.
                let result = runner.dispatch(pso, i, &case, tagged && wide == 0);
                let mut diffs = expected
                    .iter()
                    .zip(&result)
                    .enumerate()
                    .filter(|(_, (a, b))| a != b);
                if let Some((index, (a, b))) = diffs.next() {
                    panic!(
                        "{hash} wide={wide} {dims:?} {pattern}: {} mismatches, first word {index} baseline {a:04x} replacement {b:04x}",
                        1 + diffs.count()
                    );
                }
                words += end - first;
            }
        }
        if i != 0 {
            for dims in [[5, 7, 8, 0], [5, 8, 7, 0]] {
                let case = Case::new(dims, "random");
                for pso in &replacements {
                    assert_eq!(runner.dispatch(pso, i, &case, false), case.data);
                }
            }
        }
        eprintln!(
            "{hash} {} cases x 2 builds, {words} output halves, zero bit differences (0 ULP)",
            cases.len()
        );
    }
    if let Ok(info) = device.cast::<ID3D12InfoQueue>() {
        // SAFETY: the queue remains live through the query.
        unsafe { assert_eq!(info.GetNumStoredMessages(), 0, "D3D12 validation messages") };
        eprintln!("D3D12 debug layer clean");
    }
}

#[test]
#[ignore = "requires native D3D12 hardware, packaged DXIL and cached 7de0f9db VSH1 baseline"]
fn gemv_7de0f9db_parity() {
    let host = Host::new().unwrap();
    assert!(host.native_16bit());
    let device = &host.device;
    let mut spec = matmul_host();
    spec.user_data.push(UserData {
        index: 5,
        slot: 0,
        root: RootType::Other(larp_shader::emit::USER_GROUP_BASE),
        dword: 0,
    });
    let root = host
        .root_signature_for(&[(&spec, D3D12_SHADER_VISIBILITY_ALL)])
        .unwrap();
    let hash = "7de0f9db96ddd295";
    let builds = MATMUL.iter().find(|(h, _)| *h == hash).unwrap().1;
    assert!(typed_matmul_supported(device, hash));
    let baseline_path = std::env::var("LARP_7DE_BASELINE")
        .expect("LARP_7DE_BASELINE points to cached 7de0f9db VSH1/DXIL");
    let raw = std::fs::read(baseline_path).unwrap();
    let baseline = if raw.starts_with(b"VSH1") {
        let len = u32::from_le_bytes(raw[8..12].try_into().unwrap()) as usize;
        raw[12..12 + len].to_vec()
    } else {
        raw
    };
    let original = host.compute_pipeline_with(&root, &baseline).unwrap();
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/shader-replace");
    let replacements = ["", "heap-2097152"].map(|sub| {
        let (_, file) = load(&folder.join(sub).join(format!("{hash}.compute.dxil"))).unwrap();
        assert!(!file.digest_set);
        assert_eq!(
            blake3::hash(&file.bytes).to_hex().as_str(),
            builds[usize::from(!sub.is_empty())]
        );
        assert!(file.bindings.iter().all(|b| declared(&spec, b, b.lower)));
        host.compute_pipeline_with(&root, &file.bytes).unwrap()
    });
    // SAFETY: query adapter and build runner resources.
    let runner = unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).unwrap();
        let adapter: IDXGIAdapter1 = factory.EnumAdapterByLuid(device.GetAdapterLuid()).unwrap();
        let desc = adapter.GetDesc1().unwrap();
        assert_eq!(desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32, 0);
        eprintln!(
            "Adapter {}",
            String::from_utf16_lossy(&desc.Description).trim_end_matches('\0')
        );
        Runner {
            device: device.clone(),
            root,
            queue: device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC::default())
                .unwrap(),
            samplers: device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER,
                    NumDescriptors: 1,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .unwrap(),
            heap: device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 606784,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .unwrap(),
        }
    };
    let dispatch_gemv = |pso: &ID3D12PipelineState, case: &Case, tagged: bool, group_base: u32| {
        let device = &runner.device;
        let bytes = (case.data.len() * 2) as u64;
        let upload = buffer(device, D3D12_HEAP_TYPE_UPLOAD, bytes + 64);
        let gpu = buffer(device, D3D12_HEAP_TYPE_DEFAULT, bytes);
        let readback = buffer(device, D3D12_HEAP_TYPE_READBACK, bytes);
        let [m, k, n, split] = case.dims;
        let mut table = [0u32; 16];
        // slot 0 = B (range 1), slot 1 = C (range 2), slot 2 = A (range 0)
        table[4..7].copy_from_slice(&[1, 2, 0]);
        table[7] = if tagged { 0x8000_0002 } else { 3 };
        // bases: C=2, A=0, B=1 -> shifted by <<3 elements inside upload buffer
        table[8..].copy_from_slice(&[
            (case.ranges[2].0 / 8) as u32 + 1,
            (case.ranges[0].0 / 8) as u32 + 1,
            (case.ranges[1].0 / 8) as u32 + 1,
            0,
            m,
            k,
            n,
            split,
        ]);
        // SAFETY: all descriptors and resources live through fence completion.
        unsafe {
            let mut p = std::ptr::null_mut();
            upload
                .Map(0, Some(&D3D12_RANGE::default()), Some(&mut p))
                .unwrap();
            p.cast::<[u32; 16]>().write(table);
            std::ptr::copy_nonoverlapping(
                case.data.as_ptr(),
                p.byte_add(64).cast(),
                case.data.len(),
            );
            upload.Unmap(0, None);
            let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
            let stride = device.GetDescriptorHandleIncrementSize(kind) as usize;
            let slot = |index| D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: runner.heap.GetCPUDescriptorHandleForHeapStart().ptr + index * stride,
            };
            for index in 0..3 {
                let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                    Format: DXGI_FORMAT_R16G16B16A16_UINT,
                    ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                    Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_UAV {
                            FirstElement: 0,
                            NumElements: (case.data.len() / 4) as u32,
                            ..Default::default()
                        },
                    },
                };
                device.CreateUnorderedAccessView(&gpu, None, Some(&desc), slot(index));
            }
            let constants = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_SRV {
                        FirstElement: if tagged { 0 } else { 8 },
                        NumElements: if tagged { 16 } else { 8 },
                        Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                        ..Default::default()
                    },
                },
            };
            device.CreateShaderResourceView(
                &upload,
                Some(&constants),
                slot(if tagged { 606783 } else { 3 }),
            );
            let ty = D3D12_COMMAND_LIST_TYPE_DIRECT;
            let alloc: ID3D12CommandAllocator = device.CreateCommandAllocator(ty).unwrap();
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, ty, &alloc, pso).unwrap();
            list.CopyBufferRegion(&gpu, 0, &upload, 64, bytes);
            list.ResourceBarrier(&[crate::host::transition(
                &gpu,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            )]);
            list.SetDescriptorHeaps(&[Some(runner.heap.clone()), Some(runner.samplers.clone())]);
            list.SetComputeRootSignature(&runner.root);
            let ud = [0u32, 0, 0, 0, 128, group_base, 0, 0];
            list.SetComputeRoot32BitConstants(0, 8, ud.as_ptr().cast(), 0);
            list.SetComputeRootShaderResourceView(1, upload.GetGPUVirtualAddress());
            let groups = n.div_ceil(16).saturating_sub(group_base).max(1);
            list.Dispatch(groups, 1, 1);
            list.ResourceBarrier(&[crate::host::transition(
                &gpu,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            list.CopyBufferRegion(&readback, 0, &gpu, 0, bytes);
            list.Close().unwrap();
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            runner
                .queue
                .ExecuteCommandLists(&[Some(list.cast().unwrap())]);
            runner.queue.Signal(&fence, 1).unwrap();
            let event = CreateEventW(None, false, false, None).unwrap();
            fence.SetEventOnCompletion(1, event).unwrap();
            let waited = WaitForSingleObject(event, 10000);
            CloseHandle(event).unwrap();
            assert_eq!(waited, WAIT_OBJECT_0);
            device.GetDeviceRemovedReason().unwrap();
            readback.Map(0, None, Some(&mut p)).unwrap();
            let result = std::slice::from_raw_parts(p.cast::<u16>(), case.data.len()).to_vec();
            readback.Unmap(0, Some(&D3D12_RANGE::default()));
            result
        }
    };
    let cases = [
        ([1, 256, 64, 0], "random", false, 0),
        ([1, 256, 64, 0], "random", false, 2),
        ([1, 256, 64, 1], "random", false, 0),
        ([1, 512, 128, 1], "random", false, 0),
        ([1, 255, 60, 0], "random", false, 0),
        ([1, 254, 48, 0], "random", false, 0),
        ([1, 253, 36, 0], "random", false, 0),
        ([1, 1, 16, 0], "random", false, 0),
        ([1, 4, 4, 0], "zeros", false, 0),
        ([1, 16, 32, 0], "denorm", true, 0),
        ([1, 64, 32, 1], "denorm", false, 0),
        ([1, 256, 64, 0], "ties", false, 0),
        ([1, 256, 64, 0], "large", false, 0),
        ([1, 256, 64, 0], "special", false, 0),
        ([0, 256, 64, 0], "random", false, 0),
        ([1, 0, 64, 0], "zeros", false, 0),
        ([1, 256, 64, 2], "random", false, 0),
    ];
    let mut checked = 0usize;
    for &(dims, pattern, tagged, gbase) in &cases {
        let mut case = Case::new([dims[0].max(1), dims[1], dims[2], dims[3]], pattern);
        case.dims = dims;
        let expected = dispatch_gemv(&original, &case, tagged, gbase);
        for (wide, pso) in replacements.iter().enumerate() {
            let result = dispatch_gemv(pso, &case, tagged && wide == 0, gbase);
            let mut diffs = expected
                .iter()
                .zip(&result)
                .enumerate()
                .filter(|(_, (a, b))| a != b);
            if let Some((index, (a, b))) = diffs.next() {
                panic!(
                    "{hash} wide={wide} {dims:?} {pattern} gbase={gbase}: {} mismatches, first word {index} baseline {a:04x} replacement {b:04x}",
                    1 + diffs.count()
                );
            }
            checked += result.len();
        }
    }
    eprintln!(
        "{hash} {} cases x 2 builds, {checked} half words checked, zero bit differences (0 ULP)",
        cases.len()
    );
    if let Ok(info) = device.cast::<ID3D12InfoQueue>() {
        // SAFETY: the queue remains live through the query.
        unsafe { assert_eq!(info.GetNumStoredMessages(), 0, "D3D12 validation messages") };
        eprintln!("D3D12 debug layer clean");
    }
}
