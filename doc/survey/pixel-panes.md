# Pixel panes from other processes

Question (2026-12-02): could panes show pixels that another process
draws? Two cases:

- **(a) a plugin pane**: a program written for temzdf hands the server
  its rendering, drawn on the CPU or on the GPU;
- **(b) any GUI application**: an ordinary GUI program shows its window
  in a pane, its rendering taken where it would go to the compositor.

The wish, from the user: a pane can give either CPU pixels or a GPU
buffer, and the server uses whichever suits each client. GPU memory
helps only the GUI client; a terminal client needs the pixels on the
CPU, and nothing reads a GPU buffer back to the CPU today.

Status: research only, no decision. **[V]** read in the source or the
official documentation on the date, **[S]** from secondary sources (blog
posts, forums, search snippets), **[?]** not confirmed in what was read.
RPC with plugins, without pixels, is
[plugin-rpc.md](plugin-rpc.md); what a terminal multiplexer is,
[multiplexer.md](multiplexer.md).

## How temzdf passes pixels today

- A scene's image is `temzdf_scene::Image { width, height, pixels }`,
  and `Pixels` (`crates/termpix-core/src/raster.rs`) is shared CPU
  bytes only.
- The server makes one frame for every client
  (`crates/temzdf-server/src/daemon.rs`): the same `Frame`, and each
  client's queue of image updates. An image of `MIN_SHARED` (64 KiB) or
  more goes over the socket as a sealed memfd with `SCM_RIGHTS`
  (`crates/temzdf-protocol/src/shared.rs`). One frame is in flight per
  client until its `FrameAck`.
- The terminal client draws the pixels with the kitty graphics protocol;
  the GUI client uploads them to the GPU (`Renderer::set_image` in
  `crates/temzdf-gui/`) and draws with wgpu.
- An out-of-process pixel pane exists already (the webview panes, built
  on the `dev-webview` branch, on `dev` since 2026-12-02): a headless Chromium driven over CDP sends its frames as PNG
  (`Page.startScreencast`), one frame in flight, acknowledged once shown.
  That is case (a) with CPU pixels and an encoded image on the way.

## Passing GPU buffers between processes

### Linux: dma-buf

- **What travels** **[V]**: a dma-buf is an fd
  (https://docs.kernel.org/driver-api/dma-buf.html). linux-dmabuf v6
  lists what goes with it (https://wayland.app/protocols/linux-dmabuf-v1):
  - per plane: fd, plane index, offset, stride, and a 64-bit modifier
    (an opaque token for the GPU's tiling and compression);
  - per buffer: width, height, a `DRM_FORMAT` code, flags.
- **Which GPU** **[V]**: the receiver must import it on a matching
  device; Vulkan compares `deviceUUID` and `driverUUID`
  (`VkPhysicalDeviceIDProperties`). What Vulkan requires for dma-buf in
  particular **[?]**.
- **Sync** **[V]**:
  - Implicit by default: the fences ride in the buffer, and `poll()` on
    the fd waits for them. `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` and
    `IMPORT_SYNC_FILE` bridge to explicit sync (kernel doc above).
  - Explicit: `linux-drm-syncobj-v1` sends a DRM syncobj timeline fd and
    acquire and release points per commit
    (https://wayland.app/protocols/linux-drm-syncobj-v1).
- **Reading it on the CPU**:
  - `mmap` on the fd is optional for the exporter, and needs
    `DMA_BUF_IOCTL_SYNC` around the access **[V]** (kernel doc).
  - A tiled or compressed buffer gives no linear view through `mmap`,
    and reads of a buffer on a discrete GPU "can be extremely slow"
    **[V]** (https://docs.pipewire.org/1.4/page_dma_buf.html).
  - Daniel Vetter on dri-devel (2020): reading dma-buf is "dead slow on
    almost everything, except integrated gpu" **[S]**.
  - So in practice: import it into Vulkan or EGL, copy on the GPU into a
    host-visible buffer, and map that. That a linear buffer can always be
    mapped **[?]**.
- **A server without a GPU**: it can forward the fd over `SCM_RIGHTS`
  and wait on implicit fences with `poll()`; reading needs a GPU except
  for linear buffers the exporter lets it map, slowly.

### Windows: shared NT handles

- **What travels** **[V]**:
  - `ID3D12Device::CreateSharedHandle` shares a heap, a committed
    resource or a fence; the receiver opens it with `OpenSharedHandle`
    (D3D12) or `OpenSharedResource1` (D3D11)
    (https://learn.microsoft.com/en-us/windows/win32/api/d3d12/nf-d3d12-id3d12device-createsharedhandle).
  - Shared heaps cannot be upload, readback or CPU-visible heaps;
    across adapters they need `SHARED_CROSS_ADAPTER` and row-major
    layouts
    (https://learn.microsoft.com/en-us/windows/win32/direct3d12/shared-heaps).
  - The handle goes to the other process with `DuplicateHandle`, and its
    value over the IPC channel. Named handles are possible, but another
    process can take the name first
    (https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/nf-dxgi1_2-idxgiresource1-createsharedhandle).
  - With it: format, size, and the adapter's LUID (Vulkan's
    `deviceLUID`).
- **Sync** **[V]**: a shared `ID3D12Fence`, or `IDXGIKeyedMutex` for
  D3D11 resources made with `SHARED_KEYEDMUTEX`. The exact semantics of
  `AcquireSync` **[?]**.
- **Reading it on the CPU** **[V]**: copy into a readback buffer (D3D12)
  or a staging resource (D3D11), wait on a fence, `Map`. Rows are
  aligned to 256 bytes **[S]**.
- **A server without a GPU**: `DuplicateHandle` needs no D3D, so it can
  forward; reading needs a D3D device on the same adapter.

### macOS: IOSurface

- **What travels** **[V]**: `IOSurfaceCreateMachPort` or
  `IOSurfaceCreateXPCObject`, opened with `IOSurfaceLookupFromMachPort`
  or `...FromXPCObject`. Global IDs are deprecated since 10.11 as
  insecure. The surface carries its size, pixel format and bytes per
  row. Metal wraps it with `makeTexture(descriptor:iosurface:plane:)`.
- **The catch**: a Mach port cannot go over a Unix socket with
  `SCM_RIGHTS`; it needs Mach or XPC messaging beside temzdf's socket.
  No source read says so in as many words **[?]**.
- **Sync** between GPU work: **[?]** (`MTLSharedEvent` is a candidate).
- **Reading it on the CPU** **[V]**: `IOSurfaceLock` / `IOSurfaceUnlock`
  and the base address; locking is "not a particularly cheap operation".
  That it needs no Metal device, and whether it copies (compressed
  surfaces on Apple silicon), **[?]**.

### In short

| | Forward without a GPU | Read on the CPU |
|---|---|---|
| Linux (dma-buf) | yes (an fd) | a GPU in practice |
| Windows (NT handle) | yes (`DuplicateHandle`) | a D3D device |
| macOS (IOSurface) | over Mach or XPC only | lock, probably no GPU **[?]** |

- **Cost of a readback**: no measurements found. The arithmetic: RGBA
  at 1080p is 8.3 MB and at 4K 33.2 MB; over PCIe 4.0 x16 (about
  32 GB/s in theory) that is 0.26 ms and 1 ms, plus the copy's
  submission and the fence wait.
- **Several GPUs**: a buffer from one GPU may not import on another, so
  a CPU fallback is needed whatever else is done.

### wgpu

The GUI client draws with wgpu; v30.0.2 (2026-11-12) **[V]**:

- **Import**: only through wgpu-hal, unsafe, wrapped with
  `Device::create_texture_from_hal`:
  - Vulkan: `texture_from_dmabuf_fd` (one plane) and, on Windows,
    `texture_from_d3d11_shared_handle`;
  - Metal and D3D12: `texture_from_raw`; the caller opens the IOSurface
    or NT handle itself.
- **Export**: none; a buffer to share would be made with the native API
  and wrapped.
- **Sync across processes**: none.
- **Moving**: on trunk, `texture_from_shared_handle` takes D3D11 or
  D3D12 handles, GLES gains dma-buf import, and a proposal to drop the
  dma-buf helper was closed (2026-11-21) as going the other way
  (https://github.com/gfx-rs/wgpu/issues/10705). Plans:
  https://github.com/gfx-rs/wgpu/issues/7819 (external memory and
  semaphores).
- **Readback**: `copy_texture_to_buffer`, then `map_async`, rows aligned
  to `COPY_BYTES_PER_ROW_ALIGNMENT` (256).

## Prior art

### GUI applications in a terminal

- **term.everything** (https://github.com/mmulet/term.everything, Go,
  AGPL-3.0, read at c8e04be) **[V]**:
  - A Wayland compositor written from scratch, without libwayland.
    Globals: `wl_compositor`, `wl_subcompositor`, `wl_shm`, `wl_seat`,
    `wl_output`, `wl_data_device_manager`, `xdg_wm_base`, and a keyboard
    grab. **No linux-dmabuf**: clients draw into shared memory, and real
    applications run.
  - Draws through chafa (kitty, iTerm2, sixel or symbols), input from
    stdin. Terminals report no key releases, so it guesses them, which
    broke games **[S]** (Show HN thread). Busy at 4K **[S]**.
  - AGPL: learn from it, do not take code.
- **blit** (https://github.com/indent-com/blit, Rust, MIT, archived
  2026-10-30) **[V]**:
  - A terminal multiplexer whose server embeds a headless Wayland
    compositor (`blit-compositor`) and shows windows in a browser.
  - Composites with Vulkan, or the CPU; each surface is encoded as
    H.264 or AV1 (dma-buf straight to VA-API), decoded by WebCodecs.
  - Each client's frame rate follows the timings it reports; X11
    through one xwayland-satellite per session.
  - The closest to temzdf's shape: a session server with a compositor
    inside and per-client pacing.
- **carbonyl** (a Chromium fork, BSD-3-Clause) draws Skia's output as
  half blocks plus real text **[S]**; xsixel, an X server that outputs
  sixel **[S]**. Neither is a kitty-protocol design.

### Compositors to embed

- **Smithay** (https://github.com/Smithay/smithay, Rust, MIT, 0.7.0,
  read at 57e6972) **[V]**:
  - Its smallest compositor, smallvil, is 1,373 lines (anvil about
    10,000).
  - Modules for linux-dmabuf, drm_syncobj, viewporter, fractional scale,
    presentation timing, input methods, pointer constraints, and Xwayland
    (an `xwm`).
  - `renderer_pixman` renders on the CPU, so shared-memory clients could
    be composed into temzdf's images without a GPU (an inference, not
    tried).
  - X11 could instead go through xwayland-satellite, as blit does.
- **gamescope** (BSD-2-Clause, read at 4d55a3a) **[V]**: imports a
  dma-buf as a Vulkan image when the buffer has one, else copies the
  shared memory through a transfer buffer
  (`vulkan_create_texture_from_wlr_buffer`); it has a headless backend
  and exports frames over PipeWire.
- **cage** (wlroots, MIT): one maximized application, nested or on DRM
  **[V]**.

### Plugins in multiplexers and editors

- **No multiplexer was found where a plugin gives pixels.**
  - Zellij: WASM plugins (wasmi, an interpreter) print ANSI text from
    `render(rows, cols)` **[V]**.
  - kitty's kittens are terminal programs in an overlay, so they can
    send graphics escapes like any program **[V]**.
  - WezTerm's plugins are Lua configuration **[V]**.
  - Neovim's external UIs get grids over msgpack-rpc: the server sends
    cells and the UI draws, the opposite direction **[V]**.
- **Surface handles in other software**:
  - Chromium's `GpuMemoryBufferHandle`: IOSurface, a dma-buf with
    modifier, a DXGI handle or an AHardwareBuffer by platform, with a
    copy into shared memory for CPU access **[V]**.
  - OBS's game capture on Windows: a DXGI shared texture over a named
    pipe, shared memory and a CPU copy in compatibility mode **[S]**.
  - The common shape: one enum of handle kinds, shared memory as the
    fallback everyone takes, and a pool of buffers instead of a handle
    per frame.

## What this means for temzdf (not decided)

- **Who reads back for terminal clients.** A server with a GPU context
  would no longer be CPU only, and its own readback is slow on Linux.
  A plugin has a GPU anyway and can read back better itself. So the
  server would tell the plugin what it wants now, as Wayland's dma-buf
  feedback does: a GPU buffer while only GUI clients are attached, CPU
  pixels when a terminal client is there, both when both are.
- **What changes in the server.**
  - `Image` holds CPU bytes only: it would become CPU pixels or a GPU
    buffer (handles, layout, modifier, device identity, sync, a release
    path).
  - Every client gets the same frame: an image would need both forms
    kept and each client sent the one it takes.
- **Any GUI application (b).** The application will not do what temzdf
  asks, so a readback would be temzdf's. But an embedded compositor that
  offers only `wl_shm` gets CPU pixels from most applications
  (term.everything shows it), and the server stays CPU only.
- **One mechanism for both.** A plugin protocol shaped like a small
  Wayland (a pool of buffers, attach, damage, commit; size and scale,
  frame callbacks and input back) is what the compositor needs anyway.
  A plugin pane could be a plain Wayland client of the embedded
  compositor, and (a) and (b) become one thing. Wayland is Linux's;
  Windows and macOS would need their own carriage of the same messages.
- **Input.** temzdf already has key releases and pixel positions from
  the GUI client and kitty's protocols, which term.everything lacks;
  guessing releases would be only for other terminals.
- **A possible order.**
  1. Shared memory only: plugin panes, and an embedded compositor
     offering `wl_shm` only.
  2. GPU buffers passed through to GUI clients, on Linux first.
  3. Windows (NT handles) and macOS (Mach or XPC).
- **Risks.** wgpu's import is unsafe, hal only, and still changing; sync
  differs per OS and wgpu has none across processes; macOS needs a
  second transport; a GPU mismatch breaks imports, so the shared-memory
  fallback must stay.
