use super::*;

#[cfg(windows)]
mod windows_tests {
    use super::*;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, IDXGIFactory4,
    };
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    use windows::core::Interface;

    struct Warp {
        device: ID3D12Device,
        queue: ID3D12CommandQueue,
        _allocator: ID3D12CommandAllocator,
        list: ID3D12GraphicsCommandList,
        fence: ID3D12Fence,
        event: HANDLE,
    }

    impl Warp {
        fn create() -> Result<Self, String> {
            // SAFETY: WARP adapter and device creation have no external state.
            unsafe {
                let factory: IDXGIFactory4 =
                    CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
                        .map_err(|e| format!("DXGI factory: {e}"))?;
                let adapter: windows::Win32::Graphics::Dxgi::IDXGIAdapter = factory
                    .EnumWarpAdapter()
                    .map_err(|e| format!("WARP adapter: {e}"))?;
                let mut device: Option<ID3D12Device> = None;
                D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device)
                    .map_err(|e| format!("D3D12 WARP device: {e}"))?;
                let device =
                    device.ok_or_else(|| "D3D12CreateDevice returned no device".to_owned())?;
                let queue = device
                    .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                        Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                        ..Default::default()
                    })
                    .map_err(|e| format!("direct queue: {e}"))?;
                let allocator = device
                    .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                    .map_err(|e| format!("command allocator: {e}"))?;
                let list = device
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                    .map_err(|e| format!("command list: {e}"))?;
                let fence = device
                    .CreateFence(0, D3D12_FENCE_FLAG_NONE)
                    .map_err(|e| format!("fence: {e}"))?;
                let event = CreateEventW(None, false, false, None)
                    .map_err(|e| format!("fence event: {e}"))?;
                Ok(Self {
                    device,
                    queue,
                    _allocator: allocator,
                    list,
                    fence,
                    event,
                })
            }
        }

        fn texture(&self, width: u32, height: u32) -> ID3D12Resource {
            let heap = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: u64::from(width),
                Height: height,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                ..Default::default()
            };
            let mut resource: Option<ID3D12Resource> = None;
            // SAFETY: plain committed texture creation on the WARP device.
            unsafe {
                self.device
                    .CreateCommittedResource(
                        &heap,
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        D3D12_RESOURCE_STATE_COMMON,
                        None,
                        &mut resource,
                    )
                    .expect("WARP texture creation");
            }
            resource.expect("CreateCommittedResource returned no texture")
        }

        fn upload_buffer(&self, bytes: &[u8]) -> ID3D12Resource {
            let heap = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_UPLOAD,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: bytes.len() as u64,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                ..Default::default()
            };
            let mut resource: Option<ID3D12Resource> = None;
            let mut mapped = std::ptr::null_mut();
            // SAFETY: upload buffer is mapped only for the size written below.
            unsafe {
                self.device
                    .CreateCommittedResource(
                        &heap,
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        D3D12_RESOURCE_STATE_GENERIC_READ,
                        None,
                        &mut resource,
                    )
                    .expect("WARP upload buffer creation");
                let resource = resource.expect("CreateCommittedResource returned no upload buffer");
                resource
                    .Map(0, None, Some(&mut mapped))
                    .expect("map upload buffer");
                assert!(!mapped.is_null());
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), mapped.cast::<u8>(), bytes.len());
                resource.Unmap(0, None);
                resource
            }
        }

        fn footprints(
            &self,
            texture: &ID3D12Resource,
        ) -> (D3D12_PLACED_SUBRESOURCE_FOOTPRINT, u64) {
            let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
            let mut total = 0;
            // SAFETY: one live texture subresource; output locations are valid.
            unsafe {
                let desc = texture.GetDesc();
                self.device.GetCopyableFootprints(
                    &desc,
                    0,
                    1,
                    0,
                    Some(&mut footprint),
                    None,
                    None,
                    Some(&mut total),
                );
            }
            (footprint, total)
        }

        fn submit_and_wait(&self) {
            // SAFETY: this test owns the open list, queue, fence, and event.
            unsafe {
                self.list.Close().expect("close WARP command list");
                let cmd: ID3D12CommandList = self.list.cast().expect("cast graphics command list");
                self.queue.ExecuteCommandLists(&[Some(cmd)]);
                self.queue
                    .Signal(&self.fence, 1)
                    .expect("signal WARP fence");
                self.fence
                    .SetEventOnCompletion(1, self.event)
                    .expect("arm WARP fence event");
                let waited = WaitForSingleObject(self.event, 30_000);
                assert_eq!(waited, WAIT_OBJECT_0, "WARP copy queue timed out");
                self.device
                    .GetDeviceRemovedReason()
                    .expect("WARP device removed");
            }
        }
    }

    impl Drop for Warp {
        fn drop(&mut self) {
            // SAFETY: this test created and owns the event handle.
            unsafe {
                let _ = CloseHandle(self.event);
            }
        }
    }

    fn texture_location(resource: &ID3D12Resource) -> D3D12_TEXTURE_COPY_LOCATION {
        D3D12_TEXTURE_COPY_LOCATION {
            // The resource remains owned by the caller for the recorded copy.
            pResource: unsafe { std::mem::transmute_copy(resource) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: 0,
            },
        }
    }

    fn placed_location(
        resource: &ID3D12Resource,
        footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    ) -> D3D12_TEXTURE_COPY_LOCATION {
        D3D12_TEXTURE_COPY_LOCATION {
            // The resource remains owned by the caller for the recorded copy.
            pResource: unsafe { std::mem::transmute_copy(resource) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: footprint,
            },
        }
    }

    fn pixel_pattern(
        width: usize,
        height: usize,
        pitch: usize,
        f: impl Fn(usize, usize) -> [u8; 4],
    ) -> Vec<u8> {
        let mut bytes = vec![0u8; pitch * height];
        for y in 0..height {
            for x in 0..width {
                let at = y * pitch + x * 4;
                bytes[at..at + 4].copy_from_slice(&f(x, y));
            }
        }
        bytes
    }

    #[test]
    fn busy_ring_skips_without_reusing_allocators_then_resizes_after_fence() {
        exercise_ring(false);
    }

    #[test]
    fn sync_uses_the_queue_entrypoint_and_fences_its_copy_back() {
        exercise_ring(true);
    }

    fn exercise_ring(sync_mode: bool) {
        let warp = match Warp::create() {
            Ok(warp) => warp,
            Err(reason) => {
                eprintln!("SKIP busy_ring: {reason}");
                return;
            }
        };
        let mut mock = Box::<MockRuntime>::default();
        let mut worker = Worker {
            api: &MOCK_API,
            context: (&raw mut *mock).cast(),
            defaults: unsafe { std::mem::zeroed() },
            applied: None,
            signature: None,
            last_frame: None,
            pending_reset: true,
            device: warp.device.clone(),
            queue: None,
            fence: warp.fence.clone(),
            next: 0,
            slots: vec![Slot::new(&warp.device).unwrap()],
            output: None,
            skipped_busy: 0,
            last_poll: Instant::now(),
            logged_running: false,
            logged_result: false,
            poisoned: false,
        };
        let color = warp.texture(8, 6);
        let cfg = Config {
            scale: 0.35,
            sync_mode,
            network_preset: 2,
            ..Config::default()
        };
        let (done, _received) = mpsc::sync_channel(0);
        let mut job = Job {
            queue: warp.queue.clone(),
            cfg,
            frame: 1,
            done,
            inputs: InFrameInputs {
                context_id: 0,
                upscale_size: [8, 6],
                color: (color.clone(), 0),
                size: [4, 3],
                depth: Some((color.clone(), 0, [4, 3])),
                motion: Some((color.clone(), 0, [4, 3])),
                motion_scale: [4.0, 3.0],
                depth_inverted: true,
                exposure: None,
                pre_exposure: 1.0,
                hdr: false,
                reset: false,
            },
        };
        // Hold the GPU queue while the host submits consecutive passes. The
        // pool must grow to capacity without waiting or losing continuity.
        let gate: ID3D12Fence =
            unsafe { warp.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.unwrap();
        unsafe { warp.queue.Wait(&gate, 1) }.unwrap();
        for submission in 1..=MAX_IN_FLIGHT + 1 {
            if submission > 2 {
                job.frame += 1;
            }
            let size = match submission {
                n if n == MAX_IN_FLIGHT - 1 => [5, 4],
                n if n >= MAX_IN_FLIGHT => [3, 2],
                _ => [4, 3],
            };
            job.inputs.size = size;
            job.inputs.depth.as_mut().unwrap().2 = size;
            job.inputs.motion.as_mut().unwrap().2 = size;
            worker.run(&job);
        }
        let reset_history = mock.resets.clone();
        let pinned_outputs: Vec<_> = worker
            .slots
            .iter()
            .filter_map(|slot| {
                slot.pins
                    .as_ref()
                    .map(|(_, output)| (output.as_raw(), slot.fence))
            })
            .collect();
        // Release the queue before any assertion can unwind the test.
        unsafe { gate.Signal(1) }.unwrap();
        unsafe { worker.fence.SetEventOnCompletion(worker.next, warp.event) }.unwrap();
        assert_eq!(
            unsafe { WaitForSingleObject(warp.event, 30_000) },
            WAIT_OBJECT_0
        );
        assert_eq!(worker.next, MAX_IN_FLIGHT as u64);
        assert_eq!(worker.skipped_busy, 1);
        assert_eq!(
            reset_history,
            [1, 1, 0, 0, 0, 0, 0, 0],
            "a repeated title frame resets tracking; render-size changes preserve it"
        );
        assert_eq!(pinned_outputs.len(), MAX_IN_FLIGHT);
        let growth = MAX_IN_FLIGHT - 2;
        let (original, grown) = (pinned_outputs[0].0, pinned_outputs[growth].0);
        assert_ne!(original, grown);
        assert!(
            pinned_outputs[..growth]
                .iter()
                .all(|&(ptr, fence)| ptr == original && fence > 0)
        );
        assert_eq!(pinned_outputs[growth + 1].0, grown);
        assert_eq!(worker.output.as_ref().unwrap().1, [5, 4]);
        assert_eq!(
            worker.queue.as_ref().map(Interface::as_raw),
            Some(warp.queue.as_raw())
        );
        assert!(worker.pending_reset);
        worker.run(&job);
        assert_eq!(
            mock.resets.last(),
            Some(&1),
            "a skipped frame invalidates temporal tracking"
        );
        job.cfg.blend_frames = 8;
        job.frame += 1;
        worker.run(&job);
        assert_eq!(
            mock.resets.last(),
            Some(&0),
            "blend changes keep temporal tracking"
        );
        job.frame += 2;
        worker.run(&job);
        assert_eq!(
            mock.resets.last(),
            Some(&1),
            "a missed present invalidates temporal tracking"
        );
        job.frame += 1;
        job.inputs.reset = true;
        worker.run(&job);
        assert_eq!(
            mock.resets.last(),
            Some(&1),
            "explicit camera cuts still reset tracking"
        );
        job.inputs.reset = false;
        job.frame += 1;
        job.inputs.context_id += 1;
        worker.run(&job);
        assert_eq!(mock.resets.last(), Some(&1), "a new FSR context resets tracking");
        job.frame += 1;
        job.inputs.upscale_size = [10, 8];
        worker.run(&job);
        assert_eq!(mock.resets.last(), Some(&1), "a new output size resets tracking");
        let submitted = MAX_IN_FLIGHT + 6;
        worker.stop();
        assert!(mock.destroyed);
        assert_eq!(mock.presents, submitted);
        assert_eq!(mock.sync_calls, if sync_mode { submitted } else { 0 });
        assert_eq!(
            mock.last_queue,
            if sync_mode {
                warp.queue.as_raw() as usize
            } else {
                0
            }
        );
        assert!(
            !mock.invalid_frame,
            "wrong command list or output state for the runtime ABI"
        );
        unsafe { warp.device.GetDeviceRemovedReason() }.unwrap();
    }

    #[test]
    fn copy_back_updates_only_active_region_on_warp() {
        let warp = match Warp::create() {
            Ok(warp) => warp,
            Err(reason) => {
                eprintln!("SKIP copy_back_updates_only_active_region_on_warp: {reason}");
                return;
            }
        };

        const COLOR_W: usize = 8;
        const COLOR_H: usize = 6;
        const REGION_W: usize = 4;
        const REGION_H: usize = 3;
        const ROW_PITCH: usize = 256;
        let color = warp.texture(COLOR_W as u32, COLOR_H as u32);
        let output = warp.texture(COLOR_W as u32, COLOR_H as u32);
        let color_footprint = warp.footprints(&color).0;
        let output_footprint = warp.footprints(&output).0;
        assert_eq!(color_footprint.Footprint.RowPitch as usize, ROW_PITCH);
        assert_eq!(output_footprint.Footprint.RowPitch as usize, ROW_PITCH);

        let sentinel = [0x11, 0x22, 0x33, 0x44];
        let initial_color = pixel_pattern(COLOR_W, COLOR_H, ROW_PITCH, |_, _| sentinel);
        let scratch_pixels = pixel_pattern(COLOR_W, COLOR_H, ROW_PITCH, |x, y| {
            [0x80 + x as u8, 0x40 + y as u8, 0x5a, 0xff]
        });
        let color_upload = warp.upload_buffer(&initial_color);
        let output_upload = warp.upload_buffer(&scratch_pixels);

        // Initialize both textures, then exercise the production copy helper
        // with both allocations larger than the 4x3 active rectangle.
        let color_dst = texture_location(&color);
        let color_src = placed_location(&color_upload, color_footprint);
        let output_dst = texture_location(&output);
        let output_src = placed_location(&output_upload, output_footprint);
        // SAFETY: both textures are COMMON; upload buffers are GENERIC_READ;
        // every copy location has a matching format and valid footprint.
        unsafe {
            transition(
                &warp.list,
                &color,
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_COPY_DEST,
            );
            transition(
                &warp.list,
                &output,
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_COPY_DEST,
            );
            warp.list
                .CopyTextureRegion(&color_dst, 0, 0, 0, &color_src, None);
            warp.list
                .CopyTextureRegion(&output_dst, 0, 0, 0, &output_src, None);
            transition(
                &warp.list,
                &color,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_COMMON,
            );
            transition(
                &warp.list,
                &output,
                D3D12_RESOURCE_STATE_COPY_DEST,
                OUTPUT_STATE,
            );
        }

        let inputs = InFrameInputs {
            context_id: 0,
            upscale_size: [COLOR_W as u32, COLOR_H as u32],
            color: (color.clone(), D3D12_RESOURCE_STATE_COMMON.0 as u32),
            size: [REGION_W as u32, REGION_H as u32],
            depth: None,
            motion: None,
            motion_scale: [1.0, 1.0],
            depth_inverted: false,
            exposure: None,
            pre_exposure: 1.0,
            hdr: false,
            reset: false,
        };
        let frame = make_frame(&inputs, Some(&warp.list), &output, false);
        assert!(frame.depth.is_null() && frame.motion.is_null() && frame.exposure.is_null());
        assert_eq!(
            (
                frame.depth_width,
                frame.depth_height,
                frame.motion_width,
                frame.motion_height
            ),
            (0, 0, 0, 0),
        );
        copy_back(&warp.list, &output, &inputs);

        let readback_heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            ..Default::default()
        };
        let readback_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: u64::from(color_footprint.Footprint.RowPitch) * COLOR_H as u64,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut readback: Option<ID3D12Resource> = None;
        // SAFETY: standard readback buffer in COPY_DEST state.
        unsafe {
            warp.device
                .CreateCommittedResource(
                    &readback_heap,
                    D3D12_HEAP_FLAG_NONE,
                    &readback_desc,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut readback,
                )
                .expect("WARP readback buffer creation");
        }
        let readback = readback.expect("CreateCommittedResource returned no readback buffer");
        // SAFETY: copy the resulting color texture into a correctly sized
        // readback footprint after transitioning it to COPY_SOURCE.
        unsafe {
            transition(
                &warp.list,
                &color,
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            );
            let to = placed_location(&readback, color_footprint);
            let from = texture_location(&color);
            warp.list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
            transition(
                &warp.list,
                &color,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
                D3D12_RESOURCE_STATE_COMMON,
            );
        }
        warp.submit_and_wait();

        let mut mapped = std::ptr::null_mut();
        let byte_count = ROW_PITCH * COLOR_H;
        // SAFETY: queue fence completed before mapping; requested range spans
        // the complete copied texture footprint.
        unsafe {
            readback
                .Map(
                    0,
                    Some(&D3D12_RANGE {
                        Begin: 0,
                        End: byte_count,
                    }),
                    Some(&mut mapped),
                )
                .expect("map WARP readback");
        }
        assert!(!mapped.is_null());
        // Copy to owned memory before unmapping so all assertions are safe.
        let actual =
            unsafe { std::slice::from_raw_parts(mapped.cast::<u8>(), byte_count).to_vec() };
        unsafe {
            readback.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
        }

        for y in 0..COLOR_H {
            for x in 0..COLOR_W {
                let at = y * ROW_PITCH + x * 4;
                let actual_pixel = &actual[at..at + 4];
                if x < REGION_W && y < REGION_H {
                    assert_eq!(
                        actual_pixel,
                        &scratch_pixels[at..at + 4],
                        "active pixel ({x},{y})"
                    );
                } else {
                    assert_eq!(actual_pixel, sentinel, "untouched pixel ({x},{y})");
                }
            }
        }
    }
}

#[derive(Default)]
struct MockRuntime {
    resets: Vec<i32>,
    presents: usize,
    sync_calls: usize,
    last_queue: usize,
    invalid_frame: bool,
    destroyed: bool,
}

unsafe extern "C" fn mock_create(_: *const CreateInfo, _: *mut *mut c_void) -> i32 {
    -1
}
unsafe extern "C" fn mock_defaults(_: *mut Settings) {}
unsafe extern "C" fn mock_set(_: *mut c_void, _: *const Settings) {}
unsafe extern "C" fn mock_process(context: *mut c_void, frame: *const Frame) -> i32 {
    // This fake intentionally records no neural work; the test exercises the
    // production ring, helper submission, copy-back and retirement fences.
    let context = unsafe { &mut *context.cast::<MockRuntime>() };
    let frame = unsafe { &*frame };
    context.resets.push(frame.reset);
    context.invalid_frame |=
        frame.command_list.is_null() || frame.output_state != OUTPUT_STATE.0 as u32;
    0
}
unsafe extern "C" fn mock_process_queue(
    context: *mut c_void,
    queue: *mut c_void,
    frame: *const Frame,
) -> i32 {
    let context = unsafe { &mut *context.cast::<MockRuntime>() };
    let frame = unsafe { &*frame };
    context.sync_calls += 1;
    context.last_queue = queue as usize;
    context.resets.push(frame.reset);
    context.invalid_frame |=
        !frame.command_list.is_null() || frame.output_state != OUTPUT_STATE.0 as u32;
    0
}
unsafe extern "C" fn mock_present(context: *mut c_void, _: *mut c_void) {
    unsafe {
        (*context.cast::<MockRuntime>()).presents += 1;
    }
}
unsafe extern "C" fn mock_status(_: *mut c_void, status: *mut Status) {
    unsafe {
        (*status).state = 1;
    }
}
unsafe extern "C" fn mock_destroy(context: *mut c_void) {
    unsafe {
        (*context.cast::<MockRuntime>()).destroyed = true;
    }
}
static MOCK_API: Api = Api {
    create: mock_create,
    defaults: mock_defaults,
    set: mock_set,
    process: mock_process,
    process_queue: Some(mock_process_queue),
    present: mock_present,
    status: mock_status,
    destroy: mock_destroy,
};
