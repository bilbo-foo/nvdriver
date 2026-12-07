# nvidia_rs guest frontend for nvpv slices (specification)

Status: RFC. Date: 2026-12-07. Reviewed by a third-party clean-room reviewer (2026-12-07): approve with changes. The "Review edits" section at the end is normative and overrides any earlier text it names.
Normative companions (with their "Review edits" sections, which bind this spec too):
- [`nvpv-protocol.md`](nvpv-protocol.md), cited as **[nvpv §n]** or **[nvpv R-n]**;
- [`mdev-host.md`](mdev-host.md), cited as **[host §n]** or **[host H-R n]**.
Overview, milestones and provenance: [`README.md`](README.md).

Clean-room statement: this document is written only from the public sources in §22 and from our own design. It contains nothing derived from NVIDIA binaries, disassembly, decompiler output, traces of the stock driver, or NVIDIA's vGPU guest/host protocol. nvdriver files are cited only for their public interfaces (names, signatures, documented behaviour); files that contain reverse-engineering notes about NVIDIA binaries were not read. What public sources do not settle is marked **OPEN** (§21). Implementers MUST NOT resolve an OPEN item from sources outside the clean-room rules, and MUST NOT resolve it by running or observing the stock NVIDIA kernel driver. The only observation of NVIDIA software this spec allows is the 2026-12-06 decision: logging which requests stock NVIDIA userspace sends to **our** frontend (§18).

Keywords MUST, MUST NOT, SHOULD, MAY as in RFC 2119.

---

## 1. Scope

The frontend is `nvidia_rs` running inside a guest VM (for example a Kubernetes worker), bound to one nvpv virtio device (one slice). It must let **stock NVIDIA 580.x userspace** run unmodified: `libcuda`, `libnvidia-encode`, `libnvcuvid`, NVML/`nvidia-smi`, `nvidia-container-toolkit` and the k8s `nvidia-device-plugin`.

The frontend has three jobs:
1. Present the Linux userspace interface that NVIDIA userspace expects: device nodes, the `NV_ESC_*` ioctl ABI, `mmap`, `poll`, procfs, and a UVM node.
2. Turn each request into either a local answer, an nvpv message, or a denial. The nvpv allowlist [nvpv §12] decides what can reach the host.
3. Keep guest processes isolated from one another inside the VM, as a bare-metal RM does for processes. The host only isolates slices from each other [nvpv §10.8]; isolation **inside** a slice is the frontend's job.

Out of scope: the host device [host]; the wire protocol [nvpv]; GPU bring-up; NVENC/NVDEC on bare metal (M2); graphics and display (nvpv v1 offers no graphics class); NVIDIA's vGPU guest driver (never used).

### 1.1 Terms

| Term | Meaning |
|---|---|
| Frontend | `nvidia_rs` in a guest, bound to an nvpv device as a virtio driver |
| Device | The nvpv virtio-pci device the guest sees (host: an mdev) |
| Escape | One `ioctl` on an NVIDIA node. Ioctl type `'F'`, number `NV_IOCTL_BASE (200) + n` for OS escapes, or an `NV_ESC_RM_*` number for RM escapes (`nv-ioctl-numbers.h`, `nv_escape.h`) |
| Client file | An open file of `/dev/nvidiactl` or `/dev/nvidia<N>`. RM clients are owned by a client file |
| Local | Answered in the guest without an nvpv message |
| Forward | Sent to the device as an nvpv message. The host may still answer it SYNTH or deny it |
| Slice generation | A counter the frontend increments at every device reset. Guest objects carry the generation they were created in |

## 2. Architecture and code layout

The frontend reuses nvdriver's existing Linux node layer and replaces only what sits behind it.

| Piece | Language | Responsibility |
|---|---|---|
| `kernel-open/nvidia/rmapi_node.c` (existing) | C | Device nodes, ioctl envelope (`nv_rs_plan`, `NV_ESC_IOCTL_XFER_CMD`), user copies, per-file context, `mmap` of map records, `poll`, procfs. It calls the Rust RM entry points `nv_rs_rmapi_prepare` / `nv_rs_rmapi_execute` / `nv_rs_rmapi_close` and friends (signatures in `rmapi_node.c:87-160`) |
| `kernel-open/nvidia/vgpu_fe.c` (new) | C | `struct virtio_driver` (id table, `validate`, `probe`, `remove`, `config_changed`, `shutdown`), virtqueue plumbing, BAR2/BAR4 region claim, `unmap_mapping_range` helpers, the UVM node personality switch. About 500 lines; no message interpretation |
| `src/nvidia/src/vgpu_fe/` (new, `#![no_std]` Rust) | Rust | Frontend core: `escape.rs` (dispositions, §5), `objects.rs` (guest object tree, ownership, §6), `controls.rs` (§7), `memory.rs` (§8), `events.rs` (§10), `uvm.rs` (§11), `session.rs` (HELLO, generations, reset, §3/§14), `log.rs` (§18). Talks to the device only through a `Transport` trait |
| `src/nvidia/src/nvpv/` (new, shared with the host) | Rust | nvpv codec and the allowlist data (`allow` records of [nvpv §12.3]). **One crate, used by both host and guest**, so the frontend's FORWARD set and the host's FORWARD/SYNTH set cannot drift (test FE-ALLOW-1) |

The frontend provides an alternative implementation of the same C→Rust entry points that the bare-metal RM provides. The personality is fixed per device: `rmapi_node.c` calls the frontend implementation for nodes created by `vgpu_fe.c`. Implementers use the bare-metal RM's entry points only by their public signatures (see the README for why).

Rules carried over from nvdriver CONTRIBUTING (via [host §1.1]): thin C, logic in `#![no_std]` Rust, kernel stack ≤ 1 KiB per frame (request/response buffers are heap or per-device preallocated), no SIMD.

## 3. Binding and initialisation

### 3.1 Virtio driver identity

- `struct virtio_device_id` table: `{ NVPV_VIRTIO_ID, VIRTIO_DEV_ANY_ID }` with `NVPV_VIRTIO_ID = 63` until OASIS allocates an ID [nvpv §2.3, R-2]. `MODULE_DEVICE_TABLE(virtio, …)` so udev autoloads `nvidia_rs` when the device appears (modalias `virtio:d0000003Fv*`). Autoload in a guest is allowed. The "no autoload before the lab soak" rule (#627) applies to the hypervisor only.
- `feature_table`: the device-specific bits of §15.2. The virtio core negotiates transport bits.
- The transport MUST be virtio-pci: `dev_is_pci(vdev->dev.parent)`. v1 has no other transport [nvpv §1]. Otherwise `probe` fails with `-ENODEV` and logs why.
- One frontend instance serves one nvpv device. A VM with several nvpv devices gets minors 0..n-1. v1 tests only one.
- If this `nvidia_rs` instance also owns a physical NVIDIA GPU (bare-metal personality), the frontend refuses to bind (`-EBUSY`, logged). One RM personality per module instance in v1.

### 3.2 `validate` (before `FEATURES_OK`) [nvpv §5, §7.1, R-4]

1. Read `magic` from device config. Mismatch with `0x5650564E` → return `-ENODEV`. The core then sets `FAILED`.
2. Read `proto_major_max`. Below 1 → `-ENODEV`.
3. Check every offered device-specific feature bit (§15.2). If `NVPV_F_SUBMIT_KICK` is offered → `-ENODEV`, logged as "host requires CHANNEL_KICK; stock userspace cannot issue it". Reason: stock userspace writes `GPPut` straight into the BAR2 page and the frontend never sees that write (§9). If OPEN-4 [nvpv] resolves to "kick needed", this whole design needs a spec change, not a frontend workaround.

### 3.3 `probe`

In this order. Any failure unwinds what was done and leaves the device reset.
1. Check `VIRTIO_F_VERSION_1` and `VIRTIO_F_ACCESS_PLATFORM` were accepted (the core enforces `VERSION_1`; the frontend checks `ACCESS_PLATFORM` itself with `virtio_has_feature`). Every address the frontend sends is produced by the DMA API of `vdev->dev.parent` [nvpv §1, §4.1].
2. Read the rest of `nvpv_config` [nvpv §5]. Check that `submit_slot_bytes == 4096`, that `submit_slots ≥ 1`, that `max_req_bytes` and `max_resp_bytes` are ≥ 4096, and that `vram_window_shmid == 1`.
3. Find the VRAM window with `virtio_get_shm_region(vdev, &r, 1)`. Its length MUST be ≥ `vram_window_bytes`. Claim it with `devm_request_mem_region` on the virtio device. The virtio-pci transport claims only the BARs of the four structure capabilities (`virtio_pci_modern_dev.c:258-294`), so BAR4 and BAR2 are free for the driver.
4. Claim BAR `submit_bar` (2) of the PCI function with `pci_request_region`. Its length MUST be ≥ `submit_slots × 4096`.
5. Find the virtqueues: controlq (index 0) and eventq (index 1) through `virtio_find_vqs`. Use the device's maximum size, at most 256 [nvpv §6.1]. Assign MSI-X vectors as the core does (config, controlq, eventq).
6. `virtio_device_ready()` (`DRIVER_OK`).
7. Post eventq buffers: 64 buffers of 64 bytes each (nvpv minimum: 16).
8. Send `HELLO` (§15.1). On `NVPV_E_ABI` or `NVPV_E_VERSION`, the frontend stays bound but **inactive**. It creates no device nodes, sets sysfs `fe_state=incompatible` and a reason, and logs once. On success, cache `nvpv_caps` (§3.5).
9. Create the device nodes and procfs entries (§4). Only now can userspace open the GPU.

The host's mdev `state` reads `active` once step 8 succeeds [host §4.4]. That is the signal a deployment's slice cycle may choose to gate on [host H-R8].

### 3.4 Module parameters (frontend-specific)

| Parameter | Default | Meaning |
|---|---|---|
| `nvpv_frontend` | `1` | `0` = do not register the virtio driver |
| `fe_rm_abi` | the build's pinned release (OPEN-8 [nvpv]; proposal `580.178.04`) | The RM release whose struct layouts the frontend's tables use. Also the driver version string (§4.4). The build carries tables for one or more releases; an unsupported value refuses to load |
| `fe_request_timeout_ms` | `30000` | §13.3 |
| `fe_log` | `off` | `off`, `deny` (log DENY and unknown requests), `all`. §18 |
| `fe_log_params` | `0` | `1` = also capture input params bytes of DENY/unknown requests. Lab only, §18 |
| `fe_event_queue` | `256` | Per-file queue of event records for `NV_ESC_RM_GET_EVENT_DATA` (§10.3) |

### 3.5 Cached capabilities

From `nvpv_caps` [nvpv §9.1] the frontend keeps: `gpu_uuid`, `mdev_uuid`, physical PCI vendor/device/subsystem IDs, `arch`/`impl`/`revision`, every limit, the exposed class list and engine list, and `cap_flags`. It MUST check `NVPV_CAP_NO_REPLAYABLE_FAULTS` and `NVPV_CAP_VRAM_SCRUBBED` are set. If not, HELLO is treated as incompatible: v1 frontends rely on both.

## 4. Userspace surface

### 4.1 Device nodes

| Node | Major:minor | Created by | Notes |
|---|---|---|---|
| `/dev/nvidiactl` | 195:255 | frontend (node layer, compat major) | control node |
| `/dev/nvidia0` (…`N`) | 195:N | frontend | one per nvpv device |
| `/dev/nvidia-uvm` | dynamic, region name `nvidia-uvm`, minor 0 | frontend UVM personality (§11) | The region name appears in `/proc/devices`, which `nvidia-modprobe` reads |
| `/dev/nvidia-uvm-tools` | same major, minor 1 | frontend | every ioctl → `NV_ERR_NOT_SUPPORTED` (profiling is denied, G7 [nvpv §16.2]) |
| `/dev/nvidia-caps/*` | node layer's `nvidia-caps` region | node layer (exists today, `rmapi_node.c:943-1010`) | MIG capability files; no MIG on Pascal |

- Major 195 comes from `nv-chardev-numbers.h` (public). nvdriver's node layer already supports the stock 195 numbers behind a parameter (`rmapi_node.c:894-905`, `6849-6905`). The frontend turns that on for its nodes. A guest never loads stock `nvidia.ko`, so there is no collision.
- Nodes are created with `device_create` (devtmpfs) at mode `0666`, matching how the node layer publishes `ModifyDeviceFiles` in `/proc/driver/nvidia/params`. `nvidia-modprobe` then has nothing to create.
- `/dev/nvidia-modeset` is not created. There is no display in a slice.

### 4.2 Module aliases (provisioning, §20)

Stock tooling runs `modprobe nvidia` and `modprobe nvidia-uvm` (`nvidia-modprobe -u`). The guest image ships `/etc/modprobe.d/nvidia-rs-fe.conf` with `alias nvidia nvidia_rs`, `alias nvidia-uvm nvidia_rs` and `alias nvidia_uvm nvidia_rs` (`modprobe.d(5)` alias directive). Loading an already-loaded module succeeds. It also blacklists `nouveau`. Stock `nvidia.ko` and `nvidia-uvm.ko` are not installed (§11.1, §20).

### 4.3 procfs

The node layer creates `/proc/driver/nvidia/{params,registry,version}` and `/proc/driver/nvidia/gpus/<bdf>/{information,power,registry}` (`rmapi_node.c:1752-1790`, `6338-6357`). The frontend fills them from §3.5:
- `<bdf>` is the **guest** bus address of the nvpv PCI function (domain:bus:device.function as the guest sees it).
- `information`: model = host `NV2080_CTRL_CMD_GPU_GET_NAME_STRING` (cached at probe), GPU UUID = ASCII slice UUID (§7.3), bus location = guest BDF, device minor = N, IRQ = the controlq vector's Linux IRQ, Video BIOS = `??.??.??.??.??` (not exposed to slices), bus type = PCIe.
- `version`: the same version string as §4.4.

### 4.4 Version string

`NV_ESC_CHECK_VERSION_STR` compares the userspace version with the kernel driver's (`nv_ioctl_rm_api_version_t`, `nv-ioctl.h`). The frontend's version string is the `fe_rm_abi` release, for example `580.178.04`. It is strict by default (`NV_RM_API_VERSION_CMD_STRICT`): stock userspace of another release is refused, as the stock driver would refuse it. `QUERY` returns the string. `RELAXED` is accepted only for the same major.

This one value ties three things together and MUST be identical: the installed userspace release, the frontend's `rm_abi` in HELLO, and the release whose header layouts the frontend's tables were generated from [nvpv R-14].

## 5. Escapes

The node layer decodes the envelope (`ioctl_policy.h`: type `'F'`, `_IOC_READ|_IOC_WRITE`, `NV_ESC_IOCTL_XFER_CMD` = 211 carries `{cmd, size, ptr}`). The frontend then sees `(escape number, top-level struct, params)`.

### 5.1 OS escapes (`nv-ioctl-numbers.h`, `nv-ioctl.h`)

| Escape | Disposition |
|---|---|
| `NV_ESC_CARD_INFO` (200) | Local. One entry per nvpv device: `valid`, `pci_info` = guest BDF with **physical** vendor/device IDs from §3.5 (the guest reports the real chip), `gpu_id` = the node layer's id for this device, `interrupt_line` = 0, `reg_address`/`reg_size` = 0, `fb_address`/`fb_size` = 0, `minor_number` = N. The zero apertures say "no direct register or FB mapping" (OPEN-FE-3) |
| `NV_ESC_REGISTER_FD` (201) | Local (node layer, existing) |
| `NV_ESC_ALLOC_OS_EVENT` (206), `NV_ESC_FREE_OS_EVENT` (207) | Local (§10.1) |
| `NV_ESC_STATUS_CODE` (209) | Local: `NV_OK`, or `NV_ERR_GPU_IS_LOST` when the device is FAILED or gone (§14) |
| `NV_ESC_CHECK_VERSION_STR` (210) | Local (§4.4) |
| `NV_ESC_ATTACH_GPUS_TO_FD` (212) | Local: records the GPU ids on the file; unknown id → `-EINVAL` |
| `NV_ESC_QUERY_DEVICE_INTR` (213) | Local: `intrStatus` 0, `status` `NV_OK` |
| `NV_ESC_SYS_PARAMS` (214) | Local: accepted and ignored (guest memblock size is not the host's concern) |
| `NV_ESC_EXPORT_TO_DMABUF_FD` (217) | Deny: `status = NV_ERR_NOT_SUPPORTED` (no dma-buf export of slice VRAM in v1) |
| `NV_ESC_WAIT_OPEN_COMPLETE` (218) | Local: `rc` 0, `adapterStatus` `NV_OK` once probe step 9 is done |
| Any other OS escape | `-ENOTTY` (as an unknown ioctl), logged (§18) |

### 5.2 RM escapes (`nv_escape.h`; structs in `nvos.h`)

Sizes below are computed from the public struct layouts (`NV_ALIGN_BYTES(8)` on 64-bit fields) and match the node layer's own checks. Escapes that the node layer receives with any other size are `-EINVAL`.

| Escape (nr) | Struct (size) | Disposition |
|---|---|---|
| `NV_ESC_RM_ALLOC` (0x2B) | `NVOS21_PARAMETERS` (32) or `NVOS64_PARAMETERS` (48) | §6.2 per class |
| `NV_ESC_RM_ALLOC_MEMORY` (0x27) | `nv_ioctl_nvos02_parameters_with_fd` (56) | §8.3: class `NV01_MEMORY_SYSTEM` (0x3E) and `NV01_MEMORY_SYSTEM_OS_DESCRIPTOR` (0x71) only; others `NV_ERR_INVALID_CLASS` |
| `NV_ESC_RM_FREE` (0x29) | `NVOS00_PARAMETERS` (16) | §6.4 |
| `NV_ESC_RM_CONTROL` (0x2A) | `NVOS54_PARAMETERS` (32) | §7 |
| `NV_ESC_RM_DUP_OBJECT` (0x34) | `NVOS55_PARAMETERS` (28) | §6.5 |
| `NV_ESC_RM_SHARE` (0x35) | `NVOS57_PARAMETERS` | §6.5: local share policy; nothing sent |
| `NV_ESC_RM_VID_HEAP_CONTROL` (0x4A) | `NVOS32_PARAMETERS` | §8.2: info functions local; every other function deny |
| `NV_ESC_RM_MAP_MEMORY` (0x4E) | `nv_ioctl_nvos33_parameters_with_fd` (56) | §8.5 |
| `NV_ESC_RM_UNMAP_MEMORY` (0x4F) | `NVOS34_PARAMETERS` | §8.5 |
| `NV_ESC_RM_MAP_MEMORY_DMA` (0x57) | `NVOS46_PARAMETERS` (64) | §8.4 → `MAP_GPU_VA` |
| `NV_ESC_RM_UNMAP_MEMORY_DMA` (0x58) | `NVOS47_PARAMETERS` | §8.4 → `UNMAP_GPU_VA` |
| `NV_ESC_RM_GET_EVENT_DATA` (0x52) | `NVOS41_PARAMETERS` (16) | §10.3 |
| `NV_ESC_RM_ACCESS_REGISTRY` (0x4D) | `NVOS38_PARAMETERS` | Local: reads return `NV_ERR_OBJECT_NOT_FOUND` (no guest registry keys in v1), writes `NV_ERR_INSUFFICIENT_PERMISSIONS`. OPEN-FE-6 |
| `NV_ESC_RM_EXPORT_OBJECT_TO_FD` (0x5C), `NV_ESC_RM_IMPORT_OBJECT_FROM_FD` (0x5D) | (OS-unix) | §6.5 (export fd, local) |
| `NV_ESC_RM_UPDATE_DEVICE_MAPPING_INFO` (0x5E) | `NVOS56_PARAMETERS` | Local: updates the frontend's map record if `pOldCpuAddress` names one of the caller's mappings; else `NV_ERR_INVALID_ARGUMENT` |
| `NV_ESC_RM_ALLOC_OBJECT` (0x28), `NV_ESC_RM_ALLOC_CONTEXT_DMA2` (0x54), `NV_ESC_RM_BIND_CONTEXT_DMA` (0x59) | | Deny: `NV_ERR_NOT_SUPPORTED`. Context DMAs (class `0x0002`) are denied [nvpv §12.1] |
| `NV_ESC_RM_CONFIG_GET/SET(_EX)` (0x32, 0x33, 0x37, 0x38), `NV_ESC_RM_I2C_ACCESS` (0x39), `NV_ESC_RM_IDLE_CHANNELS` (0x41), `NV_ESC_RM_ADD_VBLANK_CALLBACK` (0x56), `NV_ESC_RM_LOCKLESS_DIAGNOSTIC` (0x5F) | | Deny: `NV_ERR_NOT_SUPPORTED`. GPU-wide or display state (G7) |

"Deny" means: the ioctl returns 0 and the struct's `status` field carries the error, as the RM ABI reports RM errors. Negative errnos are reserved for envelope errors (bad size, `-EFAULT`, unknown escape).

Flags on the generic headers:
- `NVOS64_PARAMETERS.flags` with `NVOS64_FLAGS_FINN_SERIALIZED`, or `NVOS54_PARAMETERS.flags` with `NVOS54_FLAGS_FINN_SERIALIZED`: v1 frontends do not parse FINN-serialized params → `NV_ERR_NOT_SUPPORTED`, logged (OPEN-FE-7). `NVOS54_FLAGS_IRQL_RAISED` and `_LOCK_BYPASS` from userspace → `NV_ERR_INVALID_FLAGS`.
- `NVOS64_PARAMETERS.pRightsRequested`: §6.6.

## 6. RM objects

### 6.1 The guest object tree

The frontend keeps, per slice generation, a tree of every live guest object: `(h_client, h_object) → { class, parent, owner file, generation, kind, host-visible: bool, local state }`. `kind` says how the object exists:
- **forwarded**: it exists on the host under the same `(h_client, h_object)`, created by `RM_ALLOC`, `MEM_DESCRIBE` or `EVENT_ALLOC`;
- **local**: it exists only in the guest (OS events, `RM_USER_SHARED_DATA`, export fds).

Handles are passed to the host unchanged. The host resolves them only in this slice [nvpv §10.8]. The frontend's tree is the authority for **ownership inside the guest** (§6.6). The host's table is the authority for what exists on the GPU.

Handle generation: when userspace passes `hObjectNew = 0` (allowed by `NVOS64`, "0 to generate"; the root client alloc commonly does it), the frontend picks the handle:
- clients: a slice-unique value from a counter in the range `0xC1D00000..0xC1DFFFFF`, skipping live values;
- other objects: a value unique within the client, from a per-client counter in `0xCAF00000..0xCAFFFFFF`.

The frontend reserves `0xFE000000..0xFEFFFFFF` in every client for its own objects (UVM layer, §11). A userspace allocation in that range → `NV_ERR_INVALID_OBJECT_HANDLE` (OPEN-FE-8 checks that stock userspace never uses it).

### 6.2 `RM_ALLOC` per class

The class must be in the exposed set from HELLO (`nvpv_caps.classes`) **or** be one of the local classes below. Otherwise `NV_ERR_INVALID_CLASS` with no message sent.

| Class | Frontend action |
|---|---|
| `NV01_ROOT` (0x0000) and its aliases in `nvos.h` (`NV01_ROOT_NON_PRIV` 0x0001, `NV01_ROOT_CLIENT` 0x0041) | Forward as `RM_ALLOC` of class `NV01_ROOT` (the only root class on the nvpv allowlist) with `h_client = h_object = handle`, `h_parent = 0` [nvpv §10.1]. Mapping the aliases to 0x0000 loses nothing: every host client of a slice is unprivileged anyway [host §7.1]. Record the client as owned by the calling file. The host forces the process-ID field; the frontend passes the process name as is |
| `NV01_DEVICE_0` (0x0080) | Local checks first: `deviceId` must be 0..(devices-1) of this guest; `hTargetClient`/`hTargetDevice` must be 0 [nvpv R-8]; `hClientShare` must be a client the caller may use (§6.6). Then forward |
| `NV20_SUBDEVICE_0` (0x2080) | Forward (`subDeviceId` 0) |
| `NV01_MEMORY_LOCAL_USER` (0x0040) | §8.2 (forward) |
| `NV01_MEMORY_SYSTEM` (0x003E) | §8.3 (guest pages + `MEM_DESCRIBE`; never `RM_ALLOC`) [nvpv §10.1] |
| `NV01_MEMORY_SYSTEM_OS_DESCRIPTOR` (0x0071) | §8.3 (pin user pages + `MEM_DESCRIBE`) |
| `NV01_MEMORY_VIRTUAL` (0x0070), `NV50_MEMORY_VIRTUAL` (0x50A0), `FERMI_VASPACE_A` (0x90F1), `FERMI_CONTEXT_SHARE_A` (0x9067), `KEPLER_CHANNEL_GROUP_A` (0xA06C) | Forward; the host applies [nvpv R-8] |
| `PASCAL_CHANNEL_GPFIFO_A` (0xC06F) | §9 (forward, then track the submit slot) |
| Engine classes (copy, compute, video encoder/decoder of [nvpv §12.1]) | Forward |
| `NV01_EVENT` (0x0005), `NV01_EVENT_OS_EVENT` (0x0079) | §10.2 (`EVENT_ALLOC`, never `RM_ALLOC`) |
| `NV01_EVENT_KERNEL_CALLBACK` (0x78), `NV01_EVENT_KERNEL_CALLBACK_EX` (0x7E) from userspace | Deny `NV_ERR_INSUFFICIENT_PERMISSIONS` (kernel clients only; the UVM layer uses them internally through §10.2) |
| `RM_USER_SHARED_DATA` (0x00DE) | Local (§12.3). OPEN-FE-4 |
| Everything else | `NV_ERR_INVALID_CLASS`, logged |

For forwarded classes the frontend checks before sending:
- `paramsSize` equals the size the shared allowlist records for this class under `fe_rm_abi`. Mismatch → `NV_ERR_INVALID_PARAM_STRUCT`, nothing sent.
- The parent exists in the tree, belongs to the same client, is of a legal parent class (shared allowlist), and the caller may use the client (§6.6).
- The params contain no `NvP64` that is forwarded as is. The shared allowlist marks pointer fields; the frontend zeroes them only where the host spec makes them "MUST be 0" or "output-zeroed" [nvpv R-6] and rejects non-zero input otherwise.

The response's params are copied back to the user's params buffer and `status` to the top-level struct. On success the object is recorded. On failure nothing is recorded [nvpv §13.1 atomicity].

### 6.3 Parent and child bookkeeping

Each object records its parent. `RM_FREE` of an object removes its subtree from the tree after the host confirms. Local objects in that subtree (OS events, map records, UVM records) are torn down by the frontend in the same step, children first.

### 6.4 `RM_FREE` and client teardown

- `NV_ESC_RM_FREE`: check that the caller may use the client and that the object exists. Then:
  1. revoke every CPU mapping the subtree holds (§8.6), and wait for the revocation;
  2. forward `RM_FREE` [nvpv §10.2];
  3. after the response, release guest-side resources: unpin and unmap guest pages of `MEM_DESCRIBE` objects in the subtree (§8.3), drop event records and the subtree.
- Step 3 runs even if the host answers `NVPV_E_RESET` or the device is lost: the host has dropped or will drop everything (§14).
- **File close** (`nv_rs_rmapi_close`): free every client the file owns, newest first, with the same steps. A process that dies without freeing therefore leaks nothing on the host or in the guest.

### 6.5 Sharing between clients: dup, share, export

- `NV_ESC_RM_DUP_OBJECT` → `RM_DUP_OBJECT` [nvpv §10.2] only if `NVPV_F_DUP_OBJECT` was negotiated; otherwise `NV_ERR_NOT_SUPPORTED`. Local check: the caller may use the destination client and **may access the source object** (it owns the source client, or the source object's share policy grants the caller's client, or the object came through an export fd the caller holds). `flags` other than `NV04_DUP_HANDLE_FLAGS_NONE` → `NV_ERR_INVALID_FLAGS` [nvpv: `flags` 0 in v1].
- `NV_ESC_RM_SHARE` (`NVOS57`): recorded locally as the object's share policy (`RS_SHARE_POLICY`, `rs_access.h`). It only widens who may later dup the object inside this guest. Nothing goes to the host.
- `NV0000_CTRL_CMD_OS_UNIX_EXPORT_OBJECT_TO_FD` / `_EXPORT_OBJECTS_TO_FD` / `_CREATE_EXPORT_OBJECT_FD` / `_IMPORT_OBJECT(S)_FROM_FD` / `_GET_EXPORT_OBJECT_INFO` and the escapes 0x5C/0x5D: local. An export fd is an anonymous-inode file that holds references to `(client, object)` entries. Import performs an `RM_DUP_OBJECT` into the importer's client. Closing the fd drops the references. Export fds are valid only within their generation.
- Cross-process CUDA IPC therefore works inside one guest. Nothing crosses slices: the host rejects any foreign client [nvpv §10.2].

### 6.6 Ownership inside the guest (process isolation)

The host only knows "this slice". Inside the guest, one process must not be able to use another process's objects, just as on bare metal. Rules (each has a test, §19.4):
1. A client is owned by the file that allocated it. Escapes naming a client succeed only from the owner file, or from a file that the owner registered with `NV_ESC_REGISTER_FD` (node layer semantics), or from the file the escape's node layer routing resolves to the owner's control file.
2. Every handle in every params field is resolved in the caller's client. The frontend never forwards a request that names a client the caller may not use, even though the host would accept it (both clients are in the slice).
3. Object access across clients goes only through §6.5.
4. CPU mappings are created only on files of the owning process (§8.5). Revocation (§8.6) runs before any backing can move to another object.
5. `pRightsRequested` (`NVOS64`): the frontend stores the requested `RS_ACCESS_MASK` and enforces it for local sharing decisions. The host object always has the slice's full rights.
6. `CAP_SYS_ADMIN` in the guest grants nothing on the host: every forwarded request runs as the slice's unprivileged host client [host §7.1]. Local operations keep the bare-metal privilege checks the node layer already applies.

## 7. Controls

### 7.1 Dispositions in the frontend

Each `(class of hObject, cmd)` has one frontend disposition, held in the shared allowlist crate next to the host disposition:

| Frontend | Meaning | Host disposition it must be consistent with |
|---|---|---|
| LOCAL | Answered from the frontend's state or `nvpv_caps`. Never sent | LOCAL [nvpv §12.2] |
| FLATTEN | A pointer-carrying control. The frontend copies the user buffers named by the `NvP64` fields, sends the flat equivalent (usually the `_V2` command), and writes the result back to the user's buffers | The flat command must be FORWARD or SYNTH |
| FORWARD | Sent as `RM_CONTROL` with the params block unchanged. The host decides FORWARD or SYNTH | FORWARD or SYNTH |
| DENY | `NV_ERR_NOT_SUPPORTED`; nothing sent | DENY or absent |

Consistency rule (test FE-ALLOW-1): a command is FORWARD in the frontend if and only if the host disposition is FORWARD or SYNTH. A command the host denies is never sent, so a denial costs no trap. Unknown commands are DENY and are logged (§18).

Before sending, the frontend checks `paramsSize` against the allowlist size for `fe_rm_abi` (`NV_ERR_INVALID_PARAM_STRUCT` on mismatch) and checks that the caller may use `hClient` (§6.6). It does **not** re-implement the host's field checks; the host is the security boundary [nvpv §16]. Handles inside params are resolved in the caller's client only as far as ownership requires (rule 2 of §6.6).

### 7.2 LOCAL set (v1)

All on `NV01_ROOT` unless named. Names from `ctrl/ctrl0000/*.h`.

| Command | Local answer |
|---|---|
| `NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION` | Version string of §4.4 |
| `NV0000_CTRL_CMD_SYSTEM_GET_CPU_INFO` | From the guest CPU (`boot_cpu_data`), as the node layer's `nv_rs_rmapi_cpu_info` already gathers |
| `NV0000_CTRL_CMD_SYSTEM_GET_FEATURES`, `_GET_PLATFORM_TYPE`, `_GET_CHIPSET_INFO` | Fixed values for "Linux guest, no special platform features". Exact field values: OPEN-FE-6 (logging + header review) |
| `NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS(_V2,_MATRIX)` | "No peer access" for every pair |
| `NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS`, `_GET_PROBED_IDS`, `_GET_DEVICE_IDS`, `_GET_ACTIVE_DEVICE_IDS`, `_ATTACH_IDS`, `_DETACH_IDS`, `_GET_INIT_STATUS`, `_ASYNC_ATTACH_ID`, `_WAIT_ATTACH_ID` | From the frontend's device list (one id per nvpv device); attach/detach are bookkeeping only |
| `NV0000_CTRL_CMD_GPU_GET_ID_INFO`, `_GET_ID_INFO_V2`, `_GET_PCI_INFO` | gpu id, device instance N, subdevice instance 0, guest BDF; physical vendor/device IDs |
| `NV0000_CTRL_CMD_GPU_GET_UUID_INFO`, `_GET_UUID_FROM_GPU_ID` | Slice UUID (§7.3). `TYPE_SHA256` → `NV_ERR_NOT_SUPPORTED` |
| `NV0000_CTRL_CMD_GPU_GET_SVM_SIZE`, `_GET_MEMOP_ENABLE`, `_QUERY_DRAIN_STATE` | 0 / disabled / not draining |
| `NV0000_CTRL_CMD_GPU_MODIFY_DRAIN_STATE`, `_DISCOVER`, `_LEGACY_CONFIG`, `_SET_NVLINK_BW_MODE`, `_DISABLE_NVLINK_INIT`, `NV0000_CTRL_CMD_PUSH_UCODE_IMAGE` | DENY |
| `NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE`, `_GET_HANDLE_INFO`, `_GET_CHILD_HANDLE`, `_OBJECTS_ARE_DUPLICATES`, `_GET_ACCESS_RIGHTS`, `_SET_INHERITED_SHARE_POLICY`, `_SHARE_OBJECT` | From the object tree (§6) |
| `NV0000_CTRL_CMD_OS_UNIX_*` | §6.5; `_GET_CONTROL_FILE_DESCRIPTOR` from the node layer; `_FLUSH_USER_CACHE` performs the cache flush on the caller's mapping; `_REFRESH_RMAPI_DEVICE_LIST` is a no-op |
| `NV0000_CTRL_CMD_EVENT_SET_NOTIFICATION` | Local (the frontend produces no system-level events in v1 except §10.5) |
| `NV0000_CTRL_CMD_GPUACCT_*`, `_SYNC_GPU_BOOST_*`, `_DIAG_*`, `_GSYNC_*`, `_VGPU_*`, `_SYSTEM_GPS_*`, `_SYSTEM_DEBUG_RMMSG_CTRL` | DENY |
| `NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION` for notifier `NV2080_NOTIFIERS_RC_ERROR` | Local (§10.5). Other notifier indices FORWARD [nvpv §12.2] |
| `NV00DE_CTRL_CMD_REQUEST_DATA_POLL` (on a local 0xDE object) | Local (§12.3) |

### 7.3 Slice GPU UUID in the guest

Binary form: the 16 bytes of `gpu_uuid` [nvpv §9.3]. ASCII form: `GPU-` followed by the canonical lower-case 8-4-4-4-12 text. This is the format `nvidia-smi -L` and the k8s device plugin print. Test vector: `gpu_uuid` `bbda6675-e1d0-5203-8959-2403e4ac67db` [nvpv §9.3] → `GPU-bbda6675-e1d0-5203-8959-2403e4ac67db`.

### 7.4 FLATTEN set (v1)

| Pointer form | Flat form sent | Note |
|---|---|---|
| `NV0080_CTRL_CMD_GPU_GET_CLASSLIST` | `NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2` (SYNTH on host) | [nvpv §12.2] names this mapping |
| `NV2080_CTRL_CMD_GPU_GET_ENGINES` | `NV2080_CTRL_CMD_GPU_GET_ENGINES_V2` | |

Each FLATTEN handler copies at most the element count the user declared, capped by the `_V2` struct's maximum, and returns `NV_ERR_INVALID_ARGUMENT` if the user pointer faults. Further pointer forms are added only through §18.3.

### 7.5 FORWARD set

Exactly the commands [nvpv §12.2] lists as FORWARD or SYNTH, including the NVML telemetry SYNTH entries once OPEN-6 [nvpv] defines them. Everything else is DENY.

## 8. Memory

### 8.1 Address rules

- Every address in a message is a DMA address from the DMA API of `vdev->dev.parent` (the nvpv PCI function), because `ACCESS_PLATFORM` is negotiated [nvpv §1, §4.1]. With no vIOMMU this equals the GPA. With a vIOMMU it is an IOVA, and the host's VFIO pin follows it (C-INT-2).
- A guest mapping MUST be direct, not bounced. Before sending a `MEM_DESCRIBE`, the frontend checks `dma_need_sync(dev, addr)` for each mapped segment; `true` means the platform would bounce or needs explicit syncs (for example swiotlb), and coherent GPU access would break. The request then fails with `NV_ERR_NOT_SUPPORTED` and a one-time log line ("bounced DMA: guest needs a vIOMMU or no swiotlb forcing").
- Every `MEM_DESCRIBE` uses 4 KiB-aligned entries, with physically contiguous runs coalesced into one entry. If the run count exceeds `max_sg_entries`, the frontend fails the allocation with `NV_ERR_NO_MEMORY` (the guest cannot describe it). It does not split an RM object across several nvpv objects.

### 8.2 VRAM (`NV01_MEMORY_LOCAL_USER`)

- `RM_ALLOC` 0x40 is forwarded. The host applies the flag allowlist and the field treatments [nvpv R-6, R-7]. The frontend pre-rejects only what it can know without the host: `NvP64 address` non-zero, or `NVOS32_ATTR_LOCATION` other than VIDMEM → `NV_ERR_INVALID_ARGUMENT` / `NV_ERR_NOT_SUPPORTED`.
- `NV_ESC_RM_VID_HEAP_CONTROL` (`NVOS32`): the functions that only report heap information are LOCAL, using `vram_quota_bytes` and the slice's used bytes from the last `NV2080_CTRL_CMD_FB_GET_INFO_V2` answer. Every allocating function is DENY: the `NVOS32` path carries user pointers and pre-dates the class-0x40 path. If logging shows stock 580 userspace still allocates through it, a FLATTEN entry to class 0x40 is added through §18.3 (OPEN-FE-6).
- The partition is scrubbed by the host [nvpv §10.4, `NVPV_CAP_VRAM_SCRUBBED`]. Inside the slice, the frontend does not scrub between guest processes, as bare-metal RM does not within one RM. OPEN-FE-9 asks whether stock userspace expects freshly allocated VRAM to be zero.

### 8.3 Guest system memory (`MEM_DESCRIBE`)

Two sources:

**RM-allocated system memory** (class 0x3E through `RM_ALLOC` or `NV_ESC_RM_ALLOC_MEMORY`):
1. Allocate guest pages with `alloc_pages` (zeroed; `__GFP_ZERO`), honouring the requested physicality (`NVOS32_ATTR_PHYSICALITY`: contiguous → one high-order allocation or `dma_alloc_pages`; otherwise order-0 pages).
2. DMA-map them (`DMA_BIDIRECTIONAL`).
3. Send `MEM_DESCRIBE{h_client, h_parent = device, h_object, attr, entries}`. `attr` cache bits come from `NVOS32_ATTR_COHERENCY` (cached / uncached / write-combined); GPU-read-only from the allocation's read-only flags.
4. Return the user's params with sizes filled and `address`/`offset` outputs zero.

**User memory** (class 0x71, `NV01_MEMORY_SYSTEM_OS_DESCRIPTOR`, `NVOS02.pMemory` = user address, `limit` = size − 1):
1. Check alignment (4 KiB) and the size cap.
2. `pin_user_pages(FOLL_LONGTERM | FOLL_WRITE)` (without `FOLL_WRITE` for read-only descriptors). `FOLL_LONGTERM` moves the pages out of movable zones first, so memory hot-unplug and compaction cannot pull them.
3. DMA-map, then `MEM_DESCRIBE` as above.

Lifetime and ordering:
- Guest pins and DMA mappings are released **only after** the host has confirmed the object is gone (`RM_FREE` response, revocation event, or completed device reset). Releasing earlier would let the guest reuse pages the GPU may still write.
- Both sides pin: the guest pin keeps the guest page stable, the host's VFIO pin keeps the host page stable [host §6.4].
- `EV_MEM_REVOKED` [nvpv §10.3, §11.2]: the VMM removed part of a described range. The frontend marks the object revoked (later use → `NV_ERR_INVALID_ADDRESS`), releases its guest pins and DMA mappings, and posts an RC error (§10.5) to the owning client's error events. A well-behaved guest cannot cause this with its own pinned pages (FOLL_LONGTERM); it indicates VMM-initiated unplug or a balloon/VMM bug.
- Pinned bytes are counted per file and in total against `max_pinned_bytes`. The frontend refuses early with `NV_ERR_NO_MEMORY` when a request would exceed the cap, rather than letting the host fail it.

### 8.4 GPU virtual addresses

`NV_ESC_RM_MAP_MEMORY_DMA` (`NVOS46`) → `MAP_GPU_VA` [nvpv §10.7]:
- `hClient`, `hDevice`, `hDma`, `hMemory`, `offset`, `length`, `flags`, `dmaOffset` map field for field.
- `hDma` naming a context DMA → `NV_ERR_NOT_SUPPORTED`.
- `flags2` MUST be `NVOS46_FLAGS2_GPU_CACHE_SNOOP_DEFAULT` (0) and `kindOverride` MUST be 0: nvpv v1 has no field for them. Otherwise `NV_ERR_NOT_SUPPORTED`, logged (OPEN-FE-10).
- The host applies the `NVOS46` allowlist [nvpv R-9].

`NV_ESC_RM_UNMAP_MEMORY_DMA` (`NVOS47`) → `UNMAP_GPU_VA`:
- `size` MUST be 0 (whole mapping) or equal to the mapped length, which the frontend tracks per `(hDma, dmaOffset)`. Partial unmap → `NV_ERR_NOT_SUPPORTED` (OPEN-FE-10).
- `NVOS47_FLAGS_DEFER_TLB_INVALIDATION` is cleared before sending. The host always completes the invalidate [nvpv R-9]; doing more than asked is safe.

### 8.5 CPU mappings

Linux protocol, as the node layer implements it today: `NV_ESC_RM_MAP_MEMORY` carries an `fd` (`nv_ioctl_nvos33_parameters_with_fd`). The escape stores a map record on that file. Userspace then calls `mmap` on that file with offset 0 (`rmapi_node.c:5920-5990`). `pLinearAddress` returns an opaque non-zero cookie, as today. The frontend keeps that protocol and only changes what backs a record:

| `hMemory` class | Backing | nvpv |
|---|---|---|
| `NV01_MEMORY_LOCAL_USER` (VRAM) | `BAR4 phys + aperture_offset`, length rounded to 4 KiB pages, write-combined (or uncached if `NVOS33_FLAGS_CACHING_TYPE` asks) | `MAP_CPU` → aperture 1 [nvpv §10.5] |
| `PASCAL_CHANNEL_GPFIFO_A` (a channel) | `BAR2 phys + slot × 4096`, one page, **uncached** [nvpv §10.6] | `MAP_CPU(channel)` → aperture 2 |
| system memory from §8.3, RM-allocated | the frontend's own guest pages (`vm_insert_pages`), cache attribute from the allocation | none |
| system memory from §8.3, OS descriptor | `NV_ERR_NOT_SUPPORTED` (the user already has it mapped; OPEN-FE-6 if userspace needs it) | none |
| `RM_USER_SHARED_DATA` | the local shared page, read-only | none |
| a device or subdevice with no memory object (register aperture) | `NV_ERR_NOT_SUPPORTED` (G1: no guest access to GPU registers) | none |

Rules:
- The map record is attached only to a file of the process that owns the client (§6.6). The `mmap` must be `VM_SHARED`, offset 0, and no larger than the record. Read-only records clear `VM_WRITE`/`VM_MAYWRITE` (node layer behaviour).
- BAR mappings use `VM_IO | VM_PFNMAP | VM_DONTEXPAND | VM_DONTDUMP` and are populated by a fault handler, so they can be revoked (§8.6).
- `NV_ESC_RM_UNMAP_MEMORY` (`NVOS34`): revoke first (§8.6), then `UNMAP_CPU` for BAR-backed records.

### 8.6 Revocation order inside the guest (normative)

The host revokes **QEMU's** mapping of a BAR range before it retargets it [nvpv §10.5]. That does not remove **guest user page tables** that point at the guest-physical BAR address. After the host reassigns a window range to another object of the same slice, a stale guest PTE would reach the new object, which may belong to another guest process. Therefore:

1. Before `UNMAP_CPU`, before `RM_FREE` of any object with a CPU mapping (VRAM object or channel), and before a device reset, the frontend calls `unmap_mapping_range()` on every file mapping that covers the range. It continues only when that call has returned (the kernel then has flushed the TLBs).
2. The frontend's fault handler checks the record's generation and state. A revoked or stale record → `VM_FAULT_SIGBUS`. The host's scratch page is not visible to a revoked guest mapping because the guest mapping no longer exists.
3. Only then is `UNMAP_CPU` / `RM_FREE` sent.

Test FE-ISO-3 checks this with two guest processes.

## 9. Channels and work submission

- Channel allocation (`NV_CHANNEL_ALLOC_PARAMS`, `alloc_channel.h`) is forwarded. The host applies [nvpv §10.6, R-8]. The frontend pre-rejects `hUserdMemory[]` / `userdOffset[]` non-zero with `NV_ERR_NOT_SUPPORTED` and logs it. If stock libcuda turns out to supply its own USERD memory on Pascal, slices cannot serve it as specified: OPEN-FE-11.
- After a successful allocation the frontend records the channel and lets userspace map its USERD page through `NV_ESC_RM_MAP_MEMORY` on the channel handle (§8.5). That mapping is the BAR2 slot page; offset 0 of the page is the public `Nvc06fControl` (`clc06f.h:48-64`): `GPGet` at `0x88`, `GPPut` at `0x8C`.
- Userspace writes pushbuffers and GPFIFO entries in its own memory (`MEM_DESCRIBE` objects or VRAM) and then writes `GPPut`. The frontend is not involved. No trap, no message.
- `NVPV_F_SUBMIT_KICK` is never accepted (§3.2).
- Channel and TSG controls go through §7 (`NVA06C_*`, `NVA06F_*`, `NV906F_*` per [nvpv §12.2]).
- `EV_CHANNEL_ERROR` handling: §10.5.

## 10. Events and notifiers

### 10.1 OS events

`NV_ESC_ALLOC_OS_EVENT` binds an event descriptor (`fd`) to `(hClient, hDevice)` in the frontend; `NV_ESC_FREE_OS_EVENT` unbinds it (`nv_ioctl_alloc_os_event_t`, `nv-ioctl.h`). Both are local.

### 10.2 Event objects

`RM_ALLOC` of `NV01_EVENT_OS_EVENT` (or `NV01_EVENT` with `hClass = NV01_EVENT_OS_EVENT`), params `NV0005_ALLOC_PARAMETERS` (`cl0005.h`):
- `hSrcResource` = the object the event attaches to; `notifyIndex` = index (bits 15:0), subdevice (23:16), flags (31:24); `data` = the OS event descriptor from §10.1.
- The frontend checks that `data` names an OS event the caller bound, that `hParentClient` is the caller's client, and that `hSrcResource` exists in it.
- It sends `EVENT_ALLOC{h_client, h_parent = hSrcResource, h_object, notify_index, cookie}` [nvpv §11.1]. The **cookie** is a frontend-generated 64-bit value, unique per generation, that indexes the frontend's event record `{file, OS event, h_client, h_event, notify_index}`. It never contains a kernel pointer (the host would see it).
- Arming (single-shot or repeat) is the normal `NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION` control (FORWARD), except the local RC index (§10.5).
- Flag bits in `notifyIndex` (`NV01_EVENT_NONSTALL_INTR`, `_BROADCAST`, `_SUBDEVICE_SPECIFIC`, `_WITHOUT_EVENT_DATA`, `_CLIENT_RM`, `nvos.h:418-436`) are passed. The host allowlists them [nvpv §11.1]. `NV01_EVENT_PERMIT_NON_ROOT_EVENT_KERNEL_CALLBACK_CREATION` from userspace → `NV_ERR_INSUFFICIENT_PERMISSIONS`.

Kernel-callback events (0x78/0x7E) are used only by the frontend's own UVM layer. They are also `EVENT_ALLOC` on the wire; their records point at a kernel callback instead of an OS event.

### 10.3 Delivery

On `EV_NOTIFY{h_client, h_event, cookie, notify_index, info32, info16, status}` [nvpv §11.2]:
1. Look up the cookie. Unknown, or from an older generation → drop and count.
2. Check that `h_client`/`h_event` match the record. Mismatch → drop, count, log (host bug).
3. Append an `NvUnixEvent{hObject = h_event, NotifyIndex, info32, info16}` (`nvos.h`, `NVOS41`) to the owning file's event queue, unless `NV01_EVENT_WITHOUT_EVENT_DATA` was set. Queue length `fe_event_queue`; when full, the oldest entry for the same `(hObject, NotifyIndex)` is replaced; if none, the new entry is dropped and the file's "lost" flag is set.
4. Set the file's pending bit and wake its waitqueue. `poll` reports `EPOLLIN | EPOLLPRI` once per posted event, as the node layer does today (`rmapi_node.c:6143-6152`).

`NV_ESC_RM_GET_EVENT_DATA` (`NVOS41`): pops one entry into `*pEvent`, sets `MoreEvents` if more remain, `status = NV_OK`. Empty queue → the status the node layer already returns for "no event" (`rmapi_node.c` uses `0x57`, which is `NV_ERR_OBJECT_NOT_FOUND` in `nvstatuscodes.h`). The frontend replaces the node layer's single pending bit with this queue; with an empty queue the behaviour is unchanged.

### 10.4 Overflow and spurious wakes

On `EV_OVERFLOW` [nvpv §11.3], the frontend signals **every** live event record once (queue entry with `info32 = info16 = 0`, then wake). Stock userspace's tolerance of this is nvpv test C-EV-5 (hardware, stock userspace).

### 10.5 Channel errors, RC notifications and Xid numbers

On `EV_CHANNEL_ERROR{h_client, h_channel, h_tsg, rc_type, engine_type, nv_status, fault_va, fault_access}` [nvpv §11.2, §13.2]:
1. Mark the channel (and the other channels of its TSG) errored in the tree. Controls on the errored channel are still forwarded; the host answers them [nvpv §13.2]. The frontend keeps the state only for its own answers and logs.
2. Map `rc_type` and `engine_type` to a public `ROBUST_CHANNEL_*` code (`nverror.h`; these are the Xid numbers of NVIDIA's public Xid catalogue):

| `rc_type` | Code |
|---|---|
| `NVPV_RC_MMU_FAULT` | `ROBUST_CHANNEL_FIFO_ERROR_MMU_ERR_FLT` (31) |
| `NVPV_RC_ENGINE_EXCEPTION` | by engine: graphics/compute `ROBUST_CHANNEL_GR_EXCEPTION` (13); copy `ROBUST_CHANNEL_CE0_ERROR` + n (39..41, 70..72, 75..77); NVENC `ROBUST_CHANNEL_NVENC0_ERROR` (47) / `_NVENC1_` (65) / `_NVENC2_` (73); NVDEC `ROBUST_CHANNEL_NVDEC0_ERROR` (68) |
| `NVPV_RC_GPFIFO_ERROR` | `ROBUST_CHANNEL_PBDMA_ERROR` (32) |
| `NVPV_RC_WATCHDOG` | `ROBUST_CHANNEL_RESETCHANNEL_VERIF_ERROR` (43, "GPU stopped processing" in the public catalogue) |
| `NVPV_RC_PREEMPT_TIMEOUT`, `NVPV_RC_HOST_REVOKED` | `ROBUST_CHANNEL_PREEMPTIVE_REMOVAL` (45) |
| slice FAILED or device lost (§14) | `ROBUST_CHANNEL_GPU_HAS_FALLEN_OFF_THE_BUS` (79) |

3. Post a notification to every local event bound to `(subdevice, NV2080_NOTIFIERS_RC_ERROR)` (`cl2080_notification.h`, index 37) in **every** client of the slice. On bare metal, error notifications are visible GPU-wide, and NVML/the device plugin listen on their own client. The payload (`info32`/`info16`) that NVML decodes into an Xid is not documented publicly: OPEN-FE-5.
4. The host writes the channel's error notifier memory if one is bound [nvpv §13.2]. The frontend does nothing more for it.
5. Log one line per error (rate-limited): process, channel, code. This is the guest's equivalent of an Xid line in the kernel log.

Effect on the k8s device plugin: its health loop ignores Xids 13, 31, 32, 43, 45, 68 and 69 as application errors (`k8s-device-plugin internal/rm/health.go:270-285`). Codes 39-41, 47, 65, 73 and 79 mark the device unhealthy. That matches what the plugin does with the same faults on bare metal. An operator choice to ignore more codes is the plugin's existing environment variable, not a driver change.

## 11. UVM

### 11.1 Finding: stock `nvidia-uvm.ko` cannot run on a slice as designed

An earlier draft of our design planned stock `nvidia-uvm.ko` from the 580 package, attached through nvdriver's UVM bridge, with "no replayable faults and no access counters" advertised. Public headers show that this does not fit nvpv's security model:
- `uvm.h` (`UvmRegisterGpuVaSpace`): "Once a VA space has been registered for a GPU, all page table updates for that VA space on that GPU will be managed by the UVM driver."
- `nv_uvm_interface.h` (`nvUvmInterfaceSetPageDirectory`): UVM hands the RM the **physical address** of its own page directory, in vidmem or sysmem, and the RM points the VA space at it.

Under nvpv the guest never writes page tables and never names a physical address [nvpv G2, §10.7]. A guest-owned page directory would let the guest map any physical address. That is the exact escape G2 forbids. Advertising fewer UVM capabilities does not change this: page-table ownership is part of UVM's basic model, not a capability.

**Normative for v1:** the guest does **not** load stock `nvidia-uvm.ko`. The frontend provides `/dev/nvidia-uvm` itself (§11.2), implementing the UVM user ABI (`uvm_ioctl.h`, `uvm_linux_ioctl.h`, semantics in `uvm.h`, all MIT) on top of nvpv. All GPU page tables stay host-owned. This replaces the earlier plan to load stock `nvidia-uvm` through the existing UVM bridge. It was **OPEN-FE-1** (decision), now closed (FE-R1). nvdriver already has a Rust UVM with its own node (`kernel-open/nvidia/uvm_node.c`, `src/nvidia/src/uvm/`). The implementer of §11 may reuse it only through public signatures, or write the subset below fresh.

### 11.2 The frontend UVM personality

The GPU is presented to UVM clients as **non-fault-capable** (the `uvm.h` term). `nvpv_caps.cap_flags` bit `NVPV_CAP_NO_REPLAYABLE_FAULTS` is the source. No replayable fault buffer, no access counters, no ATS, no HMM, no peer access.

| Ioctl (`uvm_ioctl.h` / `uvm_linux_ioctl.h`) | v1 behaviour |
|---|---|
| `UVM_INITIALIZE`, `UVM_MM_INITIALIZE` | Create the per-file UVM context. `UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE` accepted; `_DISABLE_HMM` accepted (HMM is never on) |
| `UVM_PAGEABLE_MEM_ACCESS`, `UVM_PAGEABLE_MEM_ACCESS_ON_GPU` | `pageableMemAccess = NV_FALSE` |
| `UVM_IS_8_SUPPORTED` | supported |
| `UVM_REGISTER_GPU`, `UVM_UNREGISTER_GPU` | Check the UUID equals the slice UUID and the RM ctrl fd / `hClient` belong to the caller (§6.6). Record |
| `UVM_REGISTER_GPU_VASPACE`, `UVM_UNREGISTER_GPU_VASPACE` | Record the user's RM VA space `(hClient, hVaSpace)`. **Page tables stay host-owned.** No page-directory hand-over happens |
| `UVM_REGISTER_CHANNEL`, `UVM_UNREGISTER_CHANNEL` | Record (no fault servicing exists to use it) |
| `UVM_CREATE_EXTERNAL_RANGE`, `UVM_MAP_EXTERNAL_ALLOCATION`, `UVM_UNMAP_EXTERNAL`, `UVM_FREE` | Map the named RM allocation into the registered VA space at the requested VA: `MAP_GPU_VA` with `DMA_OFFSET_FIXED` on the user's VA space, via a VA reservation the UVM layer allocates in the user's client from the reserved handle range (§6.1). Unmap with `UNMAP_GPU_VA` |
| `UVM_ALLOC_SEMAPHORE_POOL` | Allocate RM system memory (§8.3), map it into the process at the requested VA (an `mmap` of the UVM file the client already reserved) and into the GPU VA space at the same VA |
| `UVM_VALIDATE_VA_RANGE`, `UVM_CLEAN_UP_ZOMBIE_RESOURCES` | Implemented against the UVM layer's own range table |
| Managed memory: `UVM_MEM_MAP` and the managed `mmap` of the UVM file, `UVM_MIGRATE`, `UVM_SET/UNSET_PREFERRED_LOCATION`, `UVM_SET/UNSET_ACCESSED_BY`, `UVM_ENABLE/DISABLE_READ_DUPLICATION`, range groups (`UVM_CREATE/DESTROY_RANGE_GROUP`, `UVM_SET_RANGE_GROUP`, `UVM_PREVENT/ALLOW_MIGRATION_RANGE_GROUPS`, `UVM_MIGRATE_RANGE_GROUP`) | v1 "system-resident" policy (§11.3) |
| `UVM_ENABLE/DISABLE_PEER_ACCESS`, `UVM_ALLOC_DEVICE_P2P`, `UVM_ENABLE/DISABLE_SYSTEM_WIDE_ATOMICS` | `NV_ERR_NOT_SUPPORTED` |
| `UVM_MAP_DYNAMIC_PARALLELISM_REGION` | `NV_ERR_NOT_SUPPORTED`, logged (OPEN-FE-2) |
| `UVM_MAP_EXTERNAL_SPARSE`, `UVM_POPULATE_PAGEABLE`, `UVM_DISCARD`, `UVM_CLEAR_ALL_ACCESS_COUNTERS` | `NV_ERR_NOT_SUPPORTED` (sparse and access counters need fault capability per `uvm.h`) |
| `UVM_TOOLS_*`, `UVM_CREATE_EVENT_QUEUE`..`UVM_EVENT_CTRL`, `UVM_ENABLE_COUNTERS`, `UVM_MAP_COUNTER`, `UVM_RUN_TEST`, `UVM_REGISTER_MPS_*` | `NV_ERR_NOT_SUPPORTED` (profiling/debug denied, G7; no MPS in v1) |
| Legacy (`UVM_RESERVE_VA`, `UVM_RELEASE_VA`, `UVM_REGION_*`, `UVM_SET_STREAM_*`, `UVM_ADD/REMOVE_SESSION`, `UVM_GET_GPU_UUID_TABLE`) | `NV_ERR_NOT_SUPPORTED`, logged |

Every ioctl returns its `rmStatus` field as the UVM ABI defines it. The ioctl return value is 0 unless the envelope is invalid.

### 11.3 Managed memory without faults (v1 policy)

`uvm.h` defines how managed ranges behave when a registered GPU is non-fault-capable: such a GPU gets mappings established up front, and operations that cannot establish them return errors. v1 implements the simplest policy consistent with that:
- Managed pages live in guest system memory, allocated and pinned by the UVM layer and described with `MEM_DESCRIBE`. They are mapped in the CPU at the range's VA and in every registered GPU VA space at the same VA, at allocation time.
- `UVM_MIGRATE` to the GPU and `SET_PREFERRED_LOCATION(GPU)` succeed without moving data: the data stays coherent in system memory, reachable from both sides. This is correct but slower than VRAM residency.
- `UVM_MIGRATE` to the CPU succeeds (it is already there).
- Read duplication and accessed-by are recorded with no effect.
- Pinned-memory budget applies (§8.3). A managed allocation over budget fails with `NV_ERR_NO_MEMORY`.

The target workloads (ffmpeg NVENC/NVDEC, CUDA filters) do not use managed memory. Whether libcuda accepts a Pascal device whose UVM reports non-fault-capable is OPEN-9 [nvpv]; the v1 policy above is what the frontend offers. If libcuda refuses, the fallback is "managed memory not supported", decided by test FE-UVM-3.

### 11.4 Kernel interface for other modules

The frontend exports **no** `nvUvmInterface*` symbols. Nothing in the guest needs them once stock `nvidia-uvm.ko` is not loaded. If a stock `nvidia-uvm.ko` is present and someone loads it, it fails to resolve symbols and does no harm.

## 12. NVML, telemetry, container runtime and the device plugin

### 12.1 What the k8s device plugin needs (read from its public source)

From `k8s-device-plugin` `internal/rm/health.go` and `nvml_devices.go` (main `df9a2c9`), with a typical time-slicing configuration (`replicas: 16`, `FAIL_ON_INIT_ERROR=false`, `NVIDIA_MIG_STRATEGY=none`, `runtimeClassName: nvidia`):

| NVML call | Frontend source |
|---|---|
| `nvmlInit`, device count, handle by index/UUID | §5.1, §7.2 LOCAL lists |
| `GetUUID` | §7.3 |
| `GetMinorNumber` → `/dev/nvidia<minor>` | §4.1; minor from §7.2 / §4.3 |
| `GetMemoryInfo` (total) | SYNTH `NV2080_CTRL_CMD_FB_GET_INFO_V2` (size = quota) [nvpv §12.2] |
| `GetCudaComputeCapability` | from architecture/GR info: SYNTH/FORWARD entries of [nvpv §12.2]. GP102 is compute capability 6.1 |
| `GetPciInfo` (for NUMA node) | §7.2 LOCAL (guest BDF) |
| `GetSupportedEventTypes`, `RegisterEvents(XidCriticalError …)`, `EventSet.Wait` | events of §10; Xid path §10.5. `RegisterEvents` returning `NOT_SUPPORTED` is tolerated by the plugin ("too old to support healthchecking"); any other failure marks the device unhealthy, so the frontend MUST make the registration succeed (FE-K8S-2) |

The plugin advertises `nvidia.com/gpu` × 16 from one device. No plugin change is needed if all rows above succeed. The rows map to RM controls that only stock NVML knows. Which ones it sends is found by §18 in the L2 harness and confirmed on silicon (OPEN-6 [nvpv]).

### 12.2 nvidia-container-toolkit

The runtime injects device nodes and driver libraries into pods. It finds the driver through NVML and `/proc/driver/nvidia/…` (§4.3) and the nodes of §4.1, including `/dev/nvidia-uvm` and `/dev/nvidia-uvm-tools`. Requirement: the node names, majors and procfs files exist exactly as listed. Test FE-K8S-1 runs a pod with `nvidia-smi` in the L2 guest.

### 12.3 `RM_USER_SHARED_DATA` (class 0x00DE)

`cl00de.h` and `ctrl00de.h` define a user-shared data page that the RM updates and userspace polls (`NV00DE_ALLOC_PARAMETERS.polledDataMask`, `NV00DE_CTRL_CMD_REQUEST_DATA_POLL`, sequence/timestamp rules in `cl00de.h`). nvpv v1 has no such class. If NVML in 580 allocates it, the frontend implements it locally:
- a zeroed guest page per object, mapped read-only through `NV_ESC_RM_MAP_MEMORY`;
- the frontend refreshes the requested fields from SYNTH telemetry controls at most every 100 ms (the host's telemetry cache period [nvpv §16.4]), following the header's write protocol (`RUSD_TIMESTAMP_WRITE_IN_PROGRESS`, then data, then timestamp);
- fields with no SYNTH source keep `RUSD_TIMESTAMP_INVALID`, which the header defines as "no data".

Whether 580 userspace needs it, and which fields, is OPEN-FE-4.

### 12.4 Utilisation

Slice-filtered utilisation is OPEN-10 [nvpv]. Until it is resolved the frontend reports whatever the host's SYNTH answer says ("not available" in v1).

## 13. Errors

### 13.1 Status mapping

The frontend writes the response's `nv_status` into the RM struct's `status` field for every forwarded request. It never invents a different status for a forwarded request, with these exceptions:

| Situation | `status` |
|---|---|
| `nvpv_err = NVPV_E_RESET` (slice failed or resetting) | `NV_ERR_GPU_IS_LOST` toward userspace, so libcuda and NVML treat the GPU as gone (a `NV_ERR_RESET_REQUIRED` would invite retries) |
| `nvpv_err = NVPV_E_PROTO`, `NVPV_E_TYPE`, `NVPV_E_STATE` on a request the frontend believed valid | frontend bug or version skew: `NV_ERR_INVALID_STATE`, logged with the request type; counter `fe_proto_errors` |
| Device FAILED, removed, or generation changed since the object was created (§14) | `NV_ERR_GPU_IS_LOST`, without sending |
| Request timeout (§13.3) | `NV_ERR_TIMEOUT` |

### 13.2 Waiting for a response

A thread that sent a request waits for its completion with `wait_event_killable`. If the process is killed:
- the request is not cancelled (the device may still write the response buffer);
- the completion handler owns the request from then on: it frees the buffers and applies the result to the object tree as usual (an object created by an orphaned `RM_ALLOC` is recorded and later freed with its client at file close).

### 13.3 Device not responding

If any controlq request is outstanding for longer than `fe_request_timeout_ms` (default 30 s, matching the reset wait of [nvpv §14.1]), the frontend treats the device as hung:
1. log once with the oldest request's type and age;
2. fail every waiter with `NV_ERR_TIMEOUT`;
3. reset the device (§14.1).
The default is long because the host may legally take up to the preemption timeout plus TSG recovery on one request [nvpv §12.3 time classes].

### 13.4 `DEVICE_NEEDS_RESET`

A configuration-change interrupt with `slice_state = FAILED` [nvpv §7.2, §13.3, §13.4] → §14.1 with reason `last_fatal`.

## 14. Reset, hot-unplug and the slice cycle

### 14.1 Frontend-initiated reset (generation change)

Triggers: `DEVICE_NEEDS_RESET`, request timeout, `HELLO` failure after a previous success, or an explicit `fe_reset` write in sysfs (root, lab use).
1. Set the device state to RESETTING. New escapes on old-generation objects fail with `NV_ERR_GPU_IS_LOST` (§13.1). New opens wait (killable) for the reset to finish.
2. Revoke every BAR2/BAR4 user mapping of the slice: `unmap_mapping_range()` over all map records (§8.6).
3. Post the Xid-79 RC notification (§10.5) and signal every event record once (§10.4), so blocked userspace wakes and sees the error.
4. Fail all outstanding requests' waiters with `NV_ERR_GPU_IS_LOST`.
5. Reset the device (`virtio_reset_device`: write 0 to `device_status`, wait until it reads 0, at least 30 s [nvpv §14.1]).
6. Now that the host has dropped all GPU mappings and unpinned everything [nvpv §14.1 steps 4-5], release guest pins and DMA mappings of every `MEM_DESCRIBE` object, and drop the generation's object tree (records stay as "lost" stubs until their files close).
7. Increment the generation. Re-run probe steps 5-8 (queues, `DRIVER_OK`, eventq, `HELLO`). The device nodes stay; the GPU is usable again for **new** clients.

Old clients stay lost. Stock userspace treats `NV_ERR_GPU_IS_LOST` as fatal for the process (CUDA context lost). Pods restart, which matches the bare-metal behaviour after an Xid 79.

If step 5 times out, the frontend sets virtio `FAILED`, keeps the nodes in the lost state and logs. Recovery is then the VM's reset (QEMU's `VFIO_DEVICE_RESET` [host §6.4]) or the slice cycle.

### 14.2 Hot-unplug (`remove`)

Triggered by PCI hot-unplug or driver unbind:
1. Steps 1-4 of §14.1.
2. Wait for in-flight escapes to leave the frontend (an SRCU or rw-semaphore read side around every escape; `remove` takes the write side).
3. Reset the device and delete the virtqueues.
4. Release all guest pins, DMA mappings, BAR regions and the shm region claim.
5. Destroy the device nodes and procfs entries of this device. Open files keep working only as "lost": every escape returns `NV_ERR_GPU_IS_LOST`, `mmap` returns `-ENODEV`, `poll` returns `EPOLLERR`, and close frees the file context.

### 14.3 Guest shutdown and the slice cycle

The host's slice cycle shuts slice VMs down before it removes mdevs and resets the GPU [host §9.2]. In the guest this is an orderly shutdown:
- If the guest kernel's `struct virtio_driver` has `.shutdown`, the frontend's `shutdown` revokes user mappings (§8.6 step 1) and calls `virtio_device_shutdown()` (`virtio.c:405-428`), which breaks the queues and resets the device.
- On older kernels the virtio core resets the device itself on shutdown (same file). The host tears the slice down at reset or close either way [nvpv §14.2].
- After the cycle, the VM boots fresh; the frontend binds with generation 0 and the same `gpu_uuid`, because the mdev UUID is unchanged [nvpv §9.3].

A guest reboot without a cycle goes through QEMU's `VFIO_DEVICE_RESET` and the same fresh bind.

### 14.4 Not supported in v1

- Suspend/hibernate: `freeze` returns `-EOPNOTSUPP`, so the guest refuses to suspend while the frontend is bound. Server guests such as Kubernetes workers do not suspend.
- Live migration: the host mdev offers no VFIO migration state, so QEMU blocks migration of slice VMs. That is the expected outcome, not a frontend job.

## 15. Versioning and feature negotiation

### 15.1 HELLO

`nvpv_hello_req` [nvpv §9.1]: `proto_major = 1`, `proto_minor` = the highest minor the frontend implements (0 in v1), `guest_page_size = 4096` (the frontend refuses to bind on kernels with another `PAGE_SIZE`), `rm_abi[] = { fe_rm_abi }` (one entry: the userspace release is fixed per guest image, §4.4), `frontend_id = "nvidia_rs-fe"`. Test vector: [nvpv §9.1]. For `580.178.04`, `rm_abi = 0x2442C804` (`(580 << 20) | (178 << 10) | 4`).

### 15.2 Device-specific features

| Bit | Frontend |
|---|---|
| `NVPV_F_COMPUTE` | MUST be offered; else refuse to bind |
| `NVPV_F_VIDEO` | Accepted if offered. Video classes then appear in the class list |
| `NVPV_F_GRAPHICS` | Not accepted in v1 |
| `NVPV_F_DUP_OBJECT` | Accepted if offered. Without it, dup/import fail with `NV_ERR_NOT_SUPPORTED` |
| `NVPV_F_TELEMETRY` | Not accepted (v1 devices do not offer it [nvpv R-5]) |
| `NVPV_F_SUBMIT_KICK` | Offered → refuse to bind (§3.2) |
| 6-23 | Not accepted |

### 15.3 Compatibility rules

- Host newer minor: the frontend uses `min(minor)` [nvpv §15]. It ignores unknown event types.
- Host does not support the frontend's `rm_abi` → inactive with reason `incompatible-abi` (§3.3 step 8). The guest image and the host must be rolled together when the userspace release changes. This is a provisioning rule (§20).
- Allowlist growth on the host does not change the protocol [nvpv §15]. The frontend's FORWARD set grows only with a frontend release that ships the updated shared allowlist crate. A host that answers a forwarded command DENIED (older host) produces `NV_ERR_NOT_SUPPORTED` to userspace, logged.

### 15.4 sysfs (`/sys/bus/virtio/devices/<dev>/nvidia_rs/`)

`fe_state` (`binding`, `active`, `incompatible`, `resetting`, `failed`, `removed`), `fe_reason`, `generation`, `gpu_uuid`, `rm_abi`, `proto` (`1.0`), `features`, counters (`requests`, `denials_local`, `denials_host`, `proto_errors`, `timeouts`, `events`, `events_dropped`, `rc_errors`, `pinned_bytes`, `window_bytes`), and `fe_reset` (root, write-only).

## 16. Concurrency and performance

- Many threads and processes issue escapes at once. Each request gets its own buffers and tag; the frontend may keep up to the controlq size in flight [nvpv §8.2]. The host executes one slice's requests in avail order, one at a time, so the frontend needs no extra ordering for dependent requests from one thread.
- A controlq spinlock protects add/kick. When the queue is full, senders wait (killable) for free descriptors.
- Notify suppression: with `EVENT_IDX` the frontend follows `virtqueue_kick_prepare` and skips notifies the device does not need [nvpv §6.2].
- Event delivery runs from the eventq callback (softirq-safe): look up the cookie under RCU, queue the entry, wake. Buffer re-posting happens in the same pass.
- The object tree is per-client (one mutex per client) plus a slice-wide RCU index for cookies and map records. No global lock is held while waiting for the device.
- Hot paths stay out of the frontend: work submission (§9) and completion polling of semaphores in mapped memory never trap.
- Expected cost: one trap per forwarded escape. Stock userspace issues many controls at context creation and few in steady state; the time is measured in FE-PERF-1.

## 17. Security

- **The frontend is not trusted by the host.** Every check the host makes is made again on the host [nvpv §16]. The frontend's checks exist for guest-internal isolation (§6.6), early errors and fewer traps.
- **Guest-internal isolation** is the frontend's job (§6.6, §8.6). A failure here lets one guest process reach another guest process's GPU memory or objects. It never lets a guest reach another slice or the host.
- No kernel pointer, guest physical address of kernel data, or other process's data ever goes into a message, except the DMA addresses of pages the frontend allocated or pinned for that object (cookies are counters, §10.2).
- Every RM-allocated system memory page is zeroed before it is described or mapped (§8.3), so userspace never sees stale guest kernel data.
- Denied surfaces: GPU registers, raw FB, dma-buf export, profiling, UVM tools, kernel-callback events from userspace, FINN-serialized params, display.

## 18. Interop logging mode (allowlist growth)

Decided on 2026-12-06 ([nvpv OPEN-7] closed): logging which RM requests stock NVIDIA userspace sends to **our** frontend. It observes NVIDIA userspace calling our driver. It never traces, runs or compares against the stock NVIDIA kernel driver, and it never disassembles or decompiles NVIDIA userspace.

### 18.1 What is recorded

`fe_log=deny` records every request the frontend or the host denied, and every unknown request; `fe_log=all` records every request. One record per request:
- time, `generation`, process `comm` (sanitised) and pid;
- interface (`ctl`, `gpu`, `uvm`, `uvm-tools`, procfs path for reads of our procfs files);
- escape number, RM class (allocs), `(class of hObject, cmd)` (controls), UVM ioctl number;
- `paramsSize`, frontend disposition, `nvpv_err`, `nv_status`;
- with `fe_log_params=1` (lab only): the input params bytes of DENY/unknown requests, at most the declared size. Output params are never recorded.

Records go to a tracepoint (`nvidia_rs_fe:request`) and to an aggregated table in debugfs (`/sys/kernel/debug/nvidia_rs_fe/seen`): one line per distinct `(interface, escape, class, cmd, size, disposition)` with a count and the first `comm`. The table is what reviewers read.

### 18.2 Where it runs

Only in our lab guests (the L2 harness of §19 and test VMs on our lab host), with workloads we choose (`nvidia-smi`, the device plugin, CUDA samples we build, ffmpeg). It is off in production images (the parameter defaults to `off`, and the guest image never sets it).

### 18.3 From a log to an allowlist entry

1. A spec author who is clean for the topic reads the public header of the command (`ctrl/*.h`, `class/*.h`).
2. They write the allowlist record [nvpv §12.3]: disposition (LOCAL, FLATTEN, FORWARD/SYNTH or DENY), size per `rm_abi`, and the treatment of every field. SYNTH answers are derived from the header's field documentation and our slice semantics, never from observed stock-driver replies.
3. A third-party reviewer checks it, as for the nvpv spec.
4. The entry lands in the shared allowlist crate with a conformance test.

The log alone never authorises anything. Seeing a request does not mean the frontend must serve it: DENY is a valid outcome. Varying our answers to watch how stock userspace reacts is **not** covered by that decision as worded: OPEN-FE-12 (decision).

## 19. Test plan

### 19.1 Layers

| Layer | What runs | Where |
|---|---|---|
| **L0 unit/loopback** | `cargo test` of `vgpu_fe` against an in-memory `Transport` connected to the host's `dispatch.rs` + `FakeBackend` (same crate code the host uses) | x86 CI runners, no VM |
| **L0 property/fuzz** | Seeded fuzz of escape inputs (sizes, handles, flags) and of device responses (malformed responses, unknown events, wrong cookies), scaled by `NV_RS_FUZZ_ITERS` as in the repo's style | CI |
| **L1/L2 harness** | [host §12.3]: L1 runs the host mdev with `vgpu_host=fake` (test build only [host H-R3]); L2 is a QEMU guest with `-device vfio-pci,sysfsdev=/sys/bus/mdev/devices/<uuid>`, running the **frontend** and, from FE-STOCK on, stock 580 userspace | CI runners with nested KVM (TCG fallback) |
| **Scripted device** | A test-build-only host mode `vgpu_host=fake` plus a per-slice script hook (sysfs, test build only): forces chosen responses, `DEVICE_NEEDS_RESET` at a chosen request, event storms, `EV_OVERFLOW`, `EV_MEM_REVOKED`, slow responses. This is the "test virtio backend" for driver-side tests; it reuses the real host device so the frontend is always tested against the real transport | L1/L2 |
| **Hardware** | Lab test VMs with real slices, after the security gate C-SEC-8..11 [host H-R12] | our GP102 lab host |

Stock userspace in L2: NVIDIA 580 userspace libraries and tools installed from the public driver package **without** its kernel modules, matching `fe_rm_abi`. The fake backend cannot execute compute or video work. Tests that need real execution are marked HW.

### 19.2 Frontend conformance tests (each pass/fail without human judgement)

Binding and session
- FE-BIND-1: wrong magic → `validate` fails, virtio `FAILED`, no nodes (driver side of C-CFG-2).
- FE-BIND-2: `proto_major_max = 0` → no bind. Device offering `SUBMIT_KICK` → no bind, reason logged.
- FE-BIND-3: device without `ACCESS_PLATFORM` → no bind (driver side of C-FEAT-1).
- FE-BIND-4: HELLO bytes equal the [nvpv §9.1] vector when built with that ABI; with `580.178.04` the ABI word is `0x2442C804`.
- FE-BIND-5: `NVPV_E_ABI` → `fe_state=incompatible`, no nodes, single log line.
- FE-BIND-6: nodes appear only after HELLO; host mdev `state` reads `active` at that point.

Nodes and OS escapes
- FE-NODE-1: majors/minors/names of §4.1; `/proc/devices` lists `nvidia-uvm`; procfs files of §4.3 with the slice UUID and guest BDF.
- FE-NODE-2: `NV_ESC_CHECK_VERSION_STR` strict/relaxed/query per §4.4.
- FE-NODE-3: every OS escape of §5.1 gives the listed result; unknown escape → `-ENOTTY` and a log record.

Objects and isolation
- FE-OBJ-1: client → device → subdevice → VA space → TSG → channel → compute object, free in reverse; host counters return to zero (with C-RM-1).
- FE-OBJ-2: `hObjectNew = 0` generation for clients and objects; reserved range rejected.
- FE-OBJ-3: process exit without frees → every client freed on the host; pins 0.
- FE-ISO-1: process B names process A's client (same numeric handle) on its own fd → `NV_ERR_INVALID_OBJECT_HANDLE` / `_INSUFFICIENT_PERMISSIONS`; **no message reaches the device** (checked with the scripted device's request counter).
- FE-ISO-2: dup/import only through §6.5; export fd closed → import fails.
- FE-ISO-3: A maps a VRAM window range and frees it; B allocates and maps; A's old user address faults (SIGBUS) and never reads B's data. Same for BAR2 slot pages of a freed channel (driver side of C-MEM-6, C-SUB-2).
- FE-ISO-4: RM-allocated system memory reads as zero at first map.

Controls
- FE-ALLOW-1: for every entry of the shared allowlist, frontend FORWARD ⇔ host FORWARD or SYNTH; LOCAL entries never reach the device; DENY entries never reach the device.
- FE-CTL-1: every LOCAL control of §7.2 answers from caps (UUID ASCII/binary vector of §7.3, PCI IDs, attached/probed lists).
- FE-CTL-2: FLATTEN controls write exactly the user-declared count; a faulting user pointer → `NV_ERR_INVALID_ARGUMENT`, no message.
- FE-CTL-3: params size ±1 → `NV_ERR_INVALID_PARAM_STRUCT` without a message (driver side of C-RM-5).
- FE-CTL-4: FINN-serialized flags → `NV_ERR_NOT_SUPPORTED`.

Memory
- FE-MEM-1: sysmem allocation: contiguous and scattered; coalescing; run count over `max_sg_entries` → `NV_ERR_NO_MEMORY`; pinned budget enforced locally (with C-MEM-3).
- FE-MEM-2: OS descriptor pin and release order: guest pins released only after the `RM_FREE` response (scripted device delays the response; pins still held during the delay).
- FE-MEM-3: forced swiotlb in the L2 guest (`swiotlb=force`) → `MEM_DESCRIBE` refused with the bounce log line.
- FE-MEM-4: vIOMMU guest (C-INT-2): sysmem objects work through IOVAs.
- FE-MEM-5: `EV_MEM_REVOKED` → object revoked, guest pins released, RC notification posted (driver side of C-MEM-4).
- FE-MEM-6: `NVOS46` with `flags2`/`kindOverride` non-zero → refused; `NVOS47` partial size → refused; `DEFER_TLB_INVALIDATION` cleared on the wire.
- FE-MEM-7: VRAM map through BAR4: pattern written by the CPU in L2 is read back through the same window (fake backend stores it); map/unmap 10,000 times without leak (C-MEM-6).

Events
- FE-EV-1: OS event + `EVENT_ALLOC` + arm + trigger → `poll` wakes, `GET_EVENT_DATA` returns the `NvUnixEvent` (driver side of C-EV-1).
- FE-EV-2: unknown cookie, old-generation cookie, mismatched handles → dropped and counted.
- FE-EV-3: `EV_OVERFLOW` → every live event signalled once (C-EV-2 driver side).
- FE-EV-4: each `rc_type` × engine → the `ROBUST_CHANNEL_*` code of §10.5 on every RC_ERROR listener of every client.
- FE-EV-5: event queue full → oldest same-key entry replaced; distinct keys → drop flag set.

UVM
- FE-UVM-1: `UVM_INITIALIZE`, `REGISTER_GPU` (wrong UUID refused), `REGISTER_GPU_VASPACE` (foreign client refused), `PAGEABLE_MEM_ACCESS` = false.
- FE-UVM-2: `MAP_EXTERNAL_ALLOCATION` at a fixed VA → `MAP_GPU_VA` with `DMA_OFFSET_FIXED` on the user's VA space; `UNMAP_EXTERNAL` → `UNMAP_GPU_VA`.
- FE-UVM-3 (HW, stock userspace): `cudaMallocManaged` + kernel + CPU read gives correct data, or the documented "not supported" outcome; result recorded and decides OPEN-9 [nvpv].
- FE-UVM-4: stock `nvidia-uvm.ko`, if loaded by hand, fails to load (unresolved symbols) without affecting the frontend.

Reset and lifecycle
- FE-RST-1: scripted `DEVICE_NEEDS_RESET` with live clients, mappings and pins → §14.1 sequence; old clients `NV_ERR_GPU_IS_LOST`; new client works; generation +1 (driver side of C-RST-1, C-LIFE-1).
- FE-RST-2: request timeout (scripted device never answers) → reset after `fe_request_timeout_ms`.
- FE-RST-3: hot-unplug (`device_del` in L2's QEMU monitor) with a process blocked in `poll` and one in an ioctl → both return; no use-after-free under KASAN; open files report lost.
- FE-RST-4: guest shutdown and reboot during load → host slice returns to `created`, pins 0 [host §6.6].
- FE-RST-5: reset during each in-flight message type → every waiter completes exactly once (driver side of C-RST-4).
- FE-RST-6: SIGKILL of a process waiting on a slow request → no leak; the orphaned object is freed at file close.

Stock userspace (L2 fake backend unless marked HW)
- FE-STOCK-1: `nvidia-smi` and `nvidia-smi -q` complete; name, UUID (`GPU-…` of §7.3), memory total = quota, driver version = `fe_rm_abi`.
- FE-STOCK-2: `cuInit` + `cuDeviceGet*` attributes succeed.
- FE-STOCK-3 (HW): `cuCtxCreate`, copies, kernels, two processes at once, the pre-Volta CUDA parity suite (M7).
- FE-STOCK-4 (HW): ffmpeg `h264_nvenc`/`hevc_nvenc` p4, `-hwaccel cuda` decode, `scale_cuda` (M8 matrix).
- FE-STOCK-5 (HW): an MMU-faulting CUDA kernel → process gets the CUDA error; NVML Xid event 31 seen by a listener; device plugin keeps the device healthy.

Kubernetes
- FE-K8S-1: in L2, a single-node Kubernetes cluster with nvidia-container-toolkit and the time-slicing device-plugin configuration of §12.1: node capacity `nvidia.com/gpu: 16`; a pod requesting one runs `nvidia-smi -L` and prints the slice UUID.
- FE-K8S-2: device-plugin health loop: `GetSupportedEventTypes` and `RegisterEvents` succeed; `EventSet.Wait` times out cleanly for 10 min with no unhealthy marks; a scripted Xid 79 marks the device unhealthy; a scripted Xid 31 does not.

Performance and robustness
- FE-PERF-1 (HW): time of `cuInit`+`cuCtxCreate`, and NVML query latency, versus bare-metal nvdriver on the same card; recorded, not gated in v1.
- FE-FUZZ-1: L0 fuzz 24 h: no panic, no leak, invariants hold (tree ⇔ host table on the loopback).
- FE-FUZZ-2: L2 syscall fuzzer (random escapes from an unprivileged process) for 24 h under KASAN/lockdep: no splat; host counters consistent.

### 19.3 Mapping to the nvpv conformance list [nvpv §17, R-17]

| nvpv test | Frontend role | FE test |
|---|---|---|
| C-PCI-1..4 | enumerates the device in q35/i440fx guests | FE-BIND-6 in each machine type |
| C-CFG-1 | reads config, reacts to `config_generation` + config interrupt | FE-RST-1 |
| C-CFG-2 | wrong magic → FAILED | FE-BIND-1 |
| C-FEAT-1, C-FEAT-2 | accepts exactly the §15.2 set; never sends un-negotiated types | FE-BIND-2/3, FE-CTL-4 |
| C-LIFE-1, C-LIFE-2 | init order; sends nothing but HELLO/PING before HELLO | FE-BIND-6, FE-RST-1 |
| C-HELLO-1, C-HELLO-2 | vector; handles `NVPV_E_VERSION`/`_ABI` | FE-BIND-4/5 |
| C-UUID-1 | same UUID across reset and reboot | FE-RST-1, FE-RST-4 |
| C-FRM-1..6 | well-formed chains; matches responses by tag; EVENT_IDX both ways | L0 codec tests, FE-FUZZ-1 |
| C-RM-1..10 | object lifecycle; never forwards what the frontend can reject; host-side denials surface as the right status | FE-OBJ-*, FE-CTL-*, FE-ALLOW-1 |
| C-MEM-1..11 | sysmem, VRAM, window, revocation, scratch | FE-MEM-*, FE-ISO-3/4 |
| C-SUB-1, C-SUB-2 | BAR2 slot mapping, uncached; freed channel's page unreachable | FE-ISO-3, FE-STOCK-3 |
| C-EV-1..5 | delivery, overflow, seq, channel errors, spurious wake | FE-EV-*, FE-STOCK-5 |
| C-RST-1..4 | reset with live state; in-flight completion | FE-RST-* |
| C-SEC-1..7, C-SEC-12 | host-side; the frontend runs as the workload driver in the HW variants | FE-STOCK-3/4 as load |
| C-SEC-8..11 | host-side gate, run with the nvpv **test** driver, not the frontend [host H-R12] | — |
| C-INT-1, C-INT-2 | binds by virtio ID; vIOMMU works | FE-BIND-6, FE-MEM-4 |

### 19.4 Gates

- Every PR: L0 tests, the kernel gate (`check_kernel_module.py`, stack, GOT, IBT), `make modules` for the supported guest kernels.
- Before any HW test with a guest workload: C-SEC-8..11 passed on the lab GPU [host H-R12].
- M7 acceptance: FE-STOCK-1..3, FE-UVM-3 recorded, FE-K8S-1/2 on silicon.

## 20. Provisioning (guest; declarative and idempotent, no hand edits)

- Install `nvidia_rs` (built by CI for the guest kernel; DKMS-free package) with the frontend enabled.
- Install NVIDIA 580 userspace **without kernel modules**, at exactly `fe_rm_abi` (§4.4). Do **not** build or install stock `nvidia.ko` or `nvidia-uvm.ko` (§11.1, pending OPEN-FE-1).
- `/etc/modprobe.d/nvidia-rs-fe.conf`: the aliases of §4.2 plus `blacklist nouveau`.
- nvidia-container-toolkit and the device plugin: unchanged.
- Host and guest images move together whenever `fe_rm_abi` changes (§15.3).

## 21. OPEN items

| ID | Item | Class | Resolution path |
|---|---|---|---|
| OPEN-FE-1 | Stock `nvidia-uvm.ko` cannot run under nvpv's page-table model (§11.1). v1 replaces it with the frontend's own UVM node | **Decision** | Sign-off before M7 (closed, FE-R1). Alternative designs (guest-owned page tables in the partition) contradict G2 and are not proposed |
| OPEN-FE-2 | Which UVM ioctls libcuda/ffmpeg issue on a non-fault-capable GPU; whether dynamic-parallelism mapping is needed | Harness (§18 logging in L2) then silicon | §18.3 process |
| OPEN-FE-3 | Whether stock userspace needs non-zero `reg_address`/`fb_address` in `NV_ESC_CARD_INFO` or sysfs PCI attributes matching the physical vendor ID (the guest sysfs shows `1af4`) | Harness | FE-STOCK-1/2 with §18 logging of our procfs reads; never by reading NVIDIA binaries |
| OPEN-FE-4 | Whether 580 NVML allocates `RM_USER_SHARED_DATA` (0xDE), and which fields it needs | Harness | §12.3 design is ready; fields come from `cl00de.h` |
| OPEN-FE-5 | The RC_ERROR notification payload NVML decodes into an Xid number | Harness + silicon; may need OPEN-FE-12 | If not derivable from public headers, Xid events may stay "not supported" (the device plugin then logs "too old to support healthchecking" and keeps the device healthy) |
| OPEN-FE-6 | Exact LOCAL answers for system controls, registry reads, `NVOS32` info, OS-descriptor CPU maps | Harness | §18.3 |
| OPEN-FE-7 | Whether 580 userspace sends FINN-serialized params on Linux | Harness | §18 |
| OPEN-FE-8 | Whether stock userspace ever chooses handles in the frontend-reserved range | Harness | §18 (`fe_log=all` handle histogram) |
| OPEN-FE-9 | Whether stock userspace assumes zeroed VRAM on allocation within one slice | Harness + silicon | If yes, a per-allocation scrub flag on the host (spec change) |
| OPEN-FE-10 | `NVOS46.flags2`/`kindOverride` and partial `NVOS47` unmaps have no nvpv v1 field | Harness | If used: nvpv minor bump with a new message type behind a feature bit [nvpv §15] |
| OPEN-FE-11 | Whether libcuda supplies its own USERD memory (`hUserdMemory`) on Pascal | Harness (fake) then silicon | If yes: spec change on both sides; never by consulting the stock driver |
| OPEN-FE-12 | Whether varying our answers to observe how stock userspace interprets them (black-box interop experiments against our own driver) is within the 2026-12-06 decision, which covers logging requests | **Decision** | Until answered: logging only |
| OPEN-FE-13 | The guest kernel version: `virtio_driver.shutdown` exists only in recent kernels; `dma_need_sync` since 5.10 | Implementer check | Fallbacks are specified in §14.3; §8.1 needs ≥ 5.10 |
| [nvpv OPEN-4] | Whether Pascal needs a kick after `GPPut`. **If yes, the frontend cannot serve stock userspace** (§3.2) | Silicon (C-SUB-1) | Blocking for this spec if "yes" |
| [nvpv OPEN-6] | NVML telemetry controls | Harness then silicon | §18 |
| [nvpv OPEN-8] | `rm_abi` / userspace release pin | Decision at M1 | Proposal `580.178.04` |
| [nvpv OPEN-9] | libcuda on a non-fault-capable Pascal | Harness, then silicon | FE-UVM-3; see OPEN-FE-1 |
| [nvpv OPEN-10] | Slice utilisation | Follow-up spec | §12.4 |

### 21.1 Cross-spec findings (not edits to the approved specs)

1. **UVM (OPEN-FE-1).** nvpv §9.1's `NVPV_CAP_NO_REPLAYABLE_FAULTS` text and the earlier design draft assume stock `nvidia-uvm` can run with reduced capabilities. Public `uvm.h`/`nv_uvm_interface.h` show it always owns the page tables. The nvpv text is still correct as a capability flag; the earlier UVM bridge plan is what changes.
2. **`NVPV_F_SUBMIT_KICK`.** nvpv §4.2 lets a host require a kick. Stock userspace can never send one. Suggest a host-spec rule: a host that needs kicks MUST NOT offer nvpv to stock-userspace guests at all (or the feature is removed).
3. **`NVOS46.flags2`, `kindOverride`, `NVOS47.size`.** `nvpv_map_gpu_va_req` / `nvpv_unmap_gpu_va_req` have no fields for them (OPEN-FE-10).
4. **RC_ERROR fan-out.** nvpv §13.2 delivers channel errors to the slice only through `EV_CHANNEL_ERROR`; this spec makes the frontend synthesise the subdevice-wide RC notification locally (§10.5). The host must therefore not also deliver RC_ERROR `EV_NOTIFY`s for the same fault, or listeners see it twice. Suggest the host spec state that `NV2080_NOTIFIERS_RC_ERROR` is not a host-armed index.
5. **Error notifier memory in system memory.** nvpv §13.2 says the host writes a bound error notifier. When that notifier is a `MEM_DESCRIBE` object, the host writes guest RAM through its pin; the host spec should say how (for example `vfio_dma_rw`).

## 22. Sources (all public)

- NVIDIA open-gpu-kernel-modules, tag `580.178.04` (MIT):
  - `kernel-open/common/inc/nv-ioctl-numbers.h` (OS escape numbers), `nv-ioctl.h` (`nv_ioctl_card_info_t`, `nv_ioctl_alloc_os_event_t`, `nv_ioctl_rm_api_version_t`, `nv_ioctl_register_fd_t`, `nv_ioctl_export_to_dma_buf_fd_t`, `nv_ioctl_wait_open_complete_t`), `nv-chardev-numbers.h`, `nv_uvm_interface.h` (`nvUvmInterfaceSetPageDirectory`, `nvUvmInterfaceGetGpuInfo` documentation).
  - `src/nvidia/arch/nvalloc/unix/include/nv_escape.h` (RM escape numbers), `nv-unix-nvos-params-wrappers.h` (`*_with_fd` wrappers).
  - `src/common/sdk/nvidia/inc/nvos.h` (`NVOS00/02/21/33/34/38/39/41/46/47/49/54/55/56/57/62/64/65_PARAMETERS`, `NvUnixEvent`, event class defines and flags at lines 385-436, `NVOS32_*`, `NVOS46_*`, `NVOS47_*`), `nverror.h` (`ROBUST_CHANNEL_*`), `nvgputypes.h` (`NvNotification`), `nvstatuscodes.h`, `rs_access.h`, `class/cl0005.h` (`NV0005_ALLOC_PARAMETERS`), `class/cl00de.h` + `ctrl/ctrl00de.h` (user shared data), `class/cl2080_notification.h` (`NV2080_NOTIFIERS_RC_ERROR` = 37), `class/clc06f.h` (`Nvc06fControl`), `alloc/alloc_channel.h`, `ctrl/ctrl0000/*.h` (client, GPU, system, OS-unix control names), `ctrl/ctrl2080/ctrl2080rc.h`.
  - `kernel-open/nvidia-uvm/uvm.h` (user API semantics, "fault-capable", `UvmRegisterGpuVaSpace`), `uvm_ioctl.h` (ioctl numbers and params), `uvm_linux_ioctl.h` (`UVM_INITIALIZE`), `uvm_types.h` (`UVM_INIT_FLAGS_*`).
- NVIDIA k8s-device-plugin main `df9a2c9` (Apache-2.0): `internal/rm/health.go` (health loop, ignored Xids), `internal/rm/nvml_devices.go` (NVML calls).
- NVIDIA public Xid catalogue (docs.nvidia.com/deploy/xid-errors), cited by the device plugin's comment, for the meaning of the `ROBUST_CHANNEL_*` numbers.
- Linux (torvalds/linux master): `drivers/virtio/virtio.c` (`validate`, `config_changed`, `virtio_device_shutdown`, `.shutdown`), `drivers/virtio/virtio_pci_modern.c` (`vp_get_shm_region`), `drivers/virtio/virtio_pci_modern_dev.c` (BARs the transport claims); kernel API documentation for `pin_user_pages(FOLL_LONGTERM)`, `dma_need_sync`, `unmap_mapping_range`, `vm_insert_pages`, `device_create`; `modprobe.d(5)`.
- OASIS virtio specification (via [nvpv §20]).
- nvdriver @3ab7efc6, public interfaces only (the cited files were checked to contain no closed-binary symbols or decompiler labels): `kernel-open/nvidia/rmapi_node.c` (Rust entry-point signatures, ioctl envelope, mmap protocol, poll, compat major 195, procfs), `rmapi_node.h`, `ioctl_policy.h`, `uvm_iface_exports.c` (export list only), `uvm_node.c` (header). File names only for `src/nvidia/src/uvm/`.
- Our specs: [nvpv], [host], and the README.

---

## Review edits (third-party clean-room review, 2026-12-07)

Every edit below is **normative**. Where it conflicts with earlier text, the edit wins. The matching edits to the companion specs are [nvpv R-20..R-24] and [host H-R15..H-R18]. Paths under `ogkm/` are relative to open-gpu-kernel-modules tag 580.178.04; `inc/` means `ogkm/src/common/sdk/nvidia/inc/`.

### FE-R1 (§11, §20, OPEN-FE-1) Own UVM node: decided
Decided on 2026-12-06: the frontend provides its own UVM node and never loads stock `nvidia-uvm`; managed memory stays in system memory with no migration. §11.1-§11.4 are therefore final, not pending. In §20, delete "pending OPEN-FE-1". The earlier design plan to use stock `nvidia-uvm` through the existing UVM bridge is superseded.

### FE-R2 (§18, OPEN-FE-12) Passive logging only: decided
Decided on 2026-12-06: interop is passive logging only. Never vary answers to probe how NVIDIA userspace reacts. Rules:
- `fe_log` and `fe_log_params` change **only** what is recorded. With logging on, every disposition, status, output params byte and timing class MUST be the same as with logging off. There is no lab mode that returns different answers.
- An allowlist entry or LOCAL answer changes only through §18.3: a spec author derives the answer from public headers, then a reviewer checks it. Running stock userspace against a candidate answer is a conformance test of a reviewed spec, not an experiment. A candidate answer that fails is a spec finding. It is never iterated against userspace behaviour until something works.
- Consequence: OPEN-FE-5 cannot be settled by trying payloads (see FE-R15).
- New test **FE-LOG-1:** replay a recorded escape sequence (FE-STOCK-1 workload) with `fe_log=off` and with `fe_log=all fe_log_params=1`. The result is byte-identical user-visible output params and statuses, and the same message stream at the scripted device.

### FE-R3 (§8.4, §9, §10.2, §21.1) Resolution of the cross-spec findings
| §21.1 item | Resolution | Where |
|---|---|---|
| 1 UVM | Decided (FE-R1). nvpv §9.1 now names the guest UVM layer as the frontend's own | [nvpv R-24] |
| 2 `SUBMIT_KICK` | A v1 device MUST NOT offer it; the type stays reserved. If silicon (C-SUB-1) shows a kick is needed, that blocks the design and needs a spec change on both sides. It is not a host option. §3.2's refusal stays as defence in depth | [nvpv R-20], [host H-R17] |
| 3 `flags2`, `kindOverride`, partial unmap | **Denied explicitly in v1**, not added. nvpv `MAP_GPU_VA` means `flags2 = 0` and no kind override. `UNMAP_GPU_VA` always removes the whole mapping. Growth only through a new message type behind a feature bit, after §18 logging shows a need | [nvpv R-21], [host H-R18] |
| 4 RC_ERROR source | `EV_CHANNEL_ERROR` is the **only** source. The host denies `EVENT_ALLOC` and `EVENT_SET_NOTIFICATION` on `NV2080_NOTIFIERS_RC_ERROR`, because the host RM raises it GPU-wide and that would leak other slices' and the host's errors into a slice | [nvpv R-22], [host H-R15] |
| 5 Error notifiers in guest RAM | The host writes through the pinned pages, only while the object is not revoked. Every host kernel mapping and memory descriptor of a `MEM_DESCRIBE` object is dropped before unpin | [nvpv R-23], [host H-R16] |

Frontend changes that follow:
- **§8.4 `NVOS46`** (`inc/nvos.h:2094-2186`):
  - `flags2 ≠ 0` → `NV_ERR_NOT_SUPPORTED`, logged. `NVOS46_FLAGS2_GPU_CACHE_SNOOP` takes effect only on fully coherent platforms (`nvos.h:2154-2164`), so v1 loses nothing.
  - `NVOS46_FLAGS_PAGE_KIND_OVERRIDE_YES` → `NV_ERR_NOT_SUPPORTED`, locally. The host denies it too [nvpv R-9].
  - `kindOverride` is **ignored** (neither sent nor checked) when `PAGE_KIND_OVERRIDE` is `NO`, because the header says it is "applied if NVOS46_FLAGS_PAGE_KIND_OVERRIDE is YES" (`nvos.h:2177`). This replaces "`kindOverride` MUST be 0".
  - `NVOS46_FLAGS_DEFER_TLB_INVALIDATION` (bit 31, `nvos.h:2149`) is cleared before sending, as for `NVOS47`. The host denies it [nvpv R-9]; the host always completes the invalidate, so clearing it is safe.
  - `length`: the header comment says "limit of region" (`nvos.h:2174`), which could mean a size or a limit. The frontend sends it as a byte count. `length == 0`, or a length that is not page-aligned → `NV_ERR_INVALID_LIMIT`, logged (OPEN-FE-14).
- **§8.4 `NVOS47`** (`nvos.h:2188-2206`): `size` ∈ {0, mapped length}, else `NV_ERR_NOT_SUPPORTED`. The nvpv `flags` field is sent as 0. `h_memory` comes from the frontend's mapping record, not from the user's `hMemory`. A mismatch with the user's `hMemory` → `NV_ERR_INVALID_ARGUMENT`.
- **§11.2 `UVM_UNMAP_EXTERNAL` / `UVM_FREE`:** a range that does not cover whole `MAP_GPU_VA` mappings → `NV_ERR_NOT_SUPPORTED` (no partial unmap on the wire).
- **§10.2:** an event object on a subdevice with notify index `NV2080_NOTIFIERS_RC_ERROR` (37, `inc/class/cl2080_notification.h:74`) is **local**. The frontend creates the record and sends **no** `EVENT_ALLOC`. Arming it stays local (§7.2). This amends "It sends `EVENT_ALLOC` …" for that one index.

### FE-R4 (§8.5, §8.6) Revocation must reach every mapping, and only that mapping (security)
§8.6 relies on `unmap_mapping_range()`. That call works on one `address_space` and a file-offset range. Today every record is mmapped at file offset 0 and the node layer rewrites `vm_pgoff` per record (`rmapi_node.c:5929-5948, 6052`). Two gaps can leave a stale PTE in a process:
- Device nodes with different inodes have different `i_mapping`s. Containers create their own `/dev/nvidia0` nodes, and `NV_ESC_RM_MAP_MEMORY` may name a file other than the one the escape came in on.
- `fork()` copies the VMA into the child.

Normative:
1. In `open`, every file of one frontend device sets `filp->f_mapping` to **one per-device `address_space`**: the `i_mapping` of a per-device anonymous inode, which is the pattern DRM uses. Then every VMA that maps the device, through any inode and in any process (fork copies included), is in that one mapping's interval tree.
2. Each map record owns a **unique page-offset range** in that `address_space`. It is allocated from a per-device range allocator and never reused while any VMA still references it. `.mmap` sets `vm_pgoff` to the record's range.
3. Revocation is `unmap_mapping_range(per-device mapping, record offset, record length, 1)`, followed by the record's state change. The fault handler checks the state, and a revoked record returns `VM_FAULT_SIGBUS`. The order of §8.6 is unchanged.
4. `vm_operations_struct`: `may_split` returns `-EINVAL` (no partial `munmap`/`mprotect` splits of a record), `mremap` returns `-EINVAL`, and `VM_DONTEXPAND` stays. `open`/`close` keep a per-record VMA count, used only for accounting and leak tests.
5. New test **FE-ISO-5:** A maps a VRAM object and a channel page, then forks. The child keeps both mappings. A third process maps the same record through a second device node with a different inode (`mknod` in a private mount namespace). A frees the objects. All three fault with SIGBUS, and none reads data that B later writes to the reused window range.

### FE-R5 (§6.6, §8.5, §11.2) Ownership is a file capability, stated precisely
Replace §6.6 rule 1 with:
- A client is **usable from file F** if and only if one of these holds:
  - F is the client's owner control file (the `/dev/nvidiactl` file that allocated it);
  - F is a `/dev/nvidia<N>` file of the same frontend whose registered control file (`NV_ESC_REGISTER_FD`) is the owner control file.
- Delete "or from the file the escape's node layer routing resolves to the owner's control file". Ownership has exactly the two cases above.
- `NV_ESC_REGISTER_FD` (`nv_ioctl_register_fd_t`, `ogkm/kernel-open/common/inc/nv-ioctl.h`): the frontend resolves `ctl_fd` with `fget`. It MUST be a `/dev/nvidiactl` file of this module (check `f_op`), else `-EINVAL`. A file registers at most once; a second registration → `-EBUSY`.
- Ownership follows the open file, not the process. Whoever holds the file (inherited across `fork`, or passed over a Unix socket) may use it, as with any Linux fd. Replace every "file of the process that owns the client" (§6.6 rule 4, §8.5 "Rules") with "a file from which the client is usable".
- `NV_ESC_RM_MAP_MEMORY`: the `fd` in `nv_ioctl_nvos33_parameters_with_fd` MUST name a `/dev/nvidia*` file of this frontend from which the client is usable. Otherwise `status = NV_ERR_INVALID_ARGUMENT`.
- `UVM_REGISTER_GPU` / `UVM_REGISTER_GPU_VASPACE`: the RM control fd in `platformParams` (`ogkm/kernel-open/nvidia-uvm/uvm.h:488`, "RM ctrl fd, hClient and hVaSpace") MUST satisfy the same rule for `hClient`. Otherwise `NV_ERR_INVALID_ARGUMENT`.
- New test **FE-ISO-6:** registering a non-`nvidiactl` fd, or a second registration, is refused. A `/dev/nvidia0` file registered to process A's control file can use A's clients. The same file registered to B's control file cannot. A map-record `fd` from which the client is not usable is refused.

### FE-R6 (§6.1) Frontend-reserved handles are not user objects
Any escape (free, control, dup source or destination, map, unmap, parent of an alloc, UVM ioctl) that names a handle in `0xFE000000..0xFEFFFFFF` as an object → `NV_ERR_INVALID_OBJECT_HANDLE`, with no message sent. When userspace frees a user object that is the parent of frontend-owned objects, the frontend tears down its own objects first, per §6.3. New test **FE-OBJ-4:** user free, control, dup and map of a reserved-range handle that exists are each refused, and nothing reaches the device.

### FE-R7 (§8.3) System-memory allocation params: no user-chosen addresses
For class `NV01_MEMORY_SYSTEM` (0x3E) the frontend allocates the pages itself. User-supplied placement is never honoured. Treatment:
- **Through `RM_ALLOC`** (`NV_MEMORY_ALLOCATION_PARAMS`, `inc/nvos.h:1605-1642`):
  - `NVOS32_ATTR_LOCATION` MUST be `PCI` (`nvos.h:1067-1070`). `VIDMEM` and `ANY` → `NV_ERR_NOT_SUPPORTED`.
  - `address` and `offset` MUST be 0 on input. Both are **output-zeroed**: userspace never learns a guest-physical or DMA address (§17).
  - `NVOS32_ALLOC_FLAGS_*`: only the set permitted by [nvpv R-7] is accepted. `FIXED_ADDRESS_ALLOCATE`, `MEMORY_HANDLE_PROVIDED`, `VIRTUAL`, `SPARSE`, `KERNEL_MAPPING_MAP`, `PERSISTENT_VIDMEM`, `PROTECTED` and every unlisted flag → `NV_ERR_NOT_SUPPORTED`.
  - `hVASpace`, `ctagOffset`, `comprCovg`, `zcullCovg` and `internalflags` MUST be 0.
  - The size is checked against the pinned budget before allocation.
- **Through `NV_ESC_RM_ALLOC_MEMORY`** (`NVOS02`): `NVOS02_FLAGS_LOCATION` (`nvos.h:193`) MUST name system memory. `pMemory` is an output, returned as the opaque value 0. Cache attributes come from `NVOS02_FLAGS_COHERENCY` (`nvos.h:196`) and physicality from `NVOS02_FLAGS_PHYSICALITY` (`nvos.h:190`). §8.3 step 3 cites `NVOS32_ATTR_COHERENCY` for the `RM_ALLOC` path only.
- New test **FE-MEM-8:** each rejected location, flag and non-zero input field → refused, with no `MEM_DESCRIBE` sent. Outputs never contain a non-zero address.

### FE-R8 (§6.4, §13.2) File close waits for that file's requests
`nv_rs_rmapi_close` first waits until every request issued from this file has completed. The wait cannot be killed (the process is already exiting). It is bounded by `fe_request_timeout_ms`; a timeout runs §13.3. Only then does close free the file's clients. A completion for an orphaned `RM_ALLOC` (§13.2) is therefore always applied before its client is freed, and its object goes with the client. Without this, a close racing an orphan could record an object under a client that no longer exists. FE-RST-6 is extended: SIGKILL during a slow `RM_ALLOC` and during a slow `MEM_DESCRIBE`. Afterwards there are no guest pins, no records and no host objects.

### FE-R9 (§10.4) Overflow never fabricates an Xid
On `EV_OVERFLOW` the frontend signals forwarded event records only. Local `RC_ERROR` listeners (FE-R3) get **no** synthetic entry. Reason: the device plugin marks a device unhealthy for every Xid event that is not on its ignore list (`k8s-device-plugin internal/rm/health.go:147-200`, ignore list `:274-282`), so a zero-payload RC entry decoded as an Xid would take the node's GPU out of service. A channel error lost in an overflow is still visible to its own process through the error notifier the host wrote [nvpv R-23]. The frontend counts overflows that may have dropped channel errors in sysfs `rc_maybe_lost`. FE-EV-3 is extended: after `EV_OVERFLOW`, no entry appears on any RC_ERROR listener.

### FE-R10 (§4.4) Version check: our policy, stated as such
Replace the second paragraph of §4.4 with the behaviour by `cmd` (`nv_ioctl_rm_api_version_t`, `ogkm/kernel-open/common/inc/nv-ioctl.h:98-110`):
- `NV_RM_API_VERSION_CMD_STRICT` (0): accept if the string equals the frontend's version string exactly.
- `NV_RM_API_VERSION_CMD_RELAXED` ('1'): accept if the major component is equal. This is **our policy**; the public header gives no semantics.
- `NV_RM_API_VERSION_CMD_QUERY` ('2'): always accept.

In every case the frontend writes its own version string into `versionString` and sets `reply` to `NV_RM_API_VERSION_REPLY_RECOGNIZED` (accept) or `_UNRECOGNIZED` (refuse). The ioctl returns 0 unless the envelope is bad. Delete "as the stock driver would refuse it", which is a claim about the stock driver that no source in §22 supports. Whether stock userspace also needs an errno on refusal is checked by FE-NODE-2 with a mismatched userspace, as a conformance outcome (OPEN-FE-6).

### FE-R11 (§10.2) More event flags denied from userspace
`NV01_EVENT_CLIENT_RM` ("RM event was allocated from client RM", `inc/nvos.h:434-435`) in a user `notifyIndex` → `NV_ERR_INSUFFICIENT_PERMISSIONS`, like `PERMIT_NON_ROOT_EVENT_KERNEL_CALLBACK_CREATION`. Client-RM delivery is not part of this design.

### FE-R12 (§6.2, §9) VA-space flags that stock libcuda may send (new OPEN-FE-15)
[nvpv R-8] denies `SHARED_MANAGEMENT`, `IS_EXTERNALLY_OWNED`, `ENABLE_PAGE_FAULTING` and (unlisted, so denied) `IS_MIRRORED` (`inc/nvos.h:3062-3110, 3166-3182`). If stock libcuda requests any of them for its context VA space, context creation fails. In v1 the frontend forwards them unchanged; the host denies and the frontend logs. If §18 logging shows them, a spec change decides whether the frontend strips them. Stripping cannot weaken slice isolation, because the host owns every page table. It does change RM semantics, so it needs a reviewed edit. OPEN-FE-15, class harness.

### FE-R13 Provenance fixes
- §6.1: delete "the root client alloc commonly does it". It describes stock userspace behaviour without a source. `NVOS64` says only "0 to generate" (`inc/nvos.h`, `NVOS64_PARAMETERS.hObjectNew`).
- §4.1: UVM minors 0 and 1 come from `ogkm/kernel-open/nvidia-uvm/uvm_common.h:46-47`; add it to §22. The `/proc/devices` region name `nvidia-uvm` and `nvidia-modprobe`'s use of it are not in a §22 source. Cite NVIDIA's public `nvidia-modprobe` repository if a clean author reads it; otherwise FE-NODE-1 with stock `nvidia-modprobe` in L2 is the evidence.
- §12.2: what nvidia-container-toolkit reads is likewise unsourced. FE-K8S-1 is the evidence; the toolkit's public source may be cited after a clean read.
- §10.5 and §12.1 line references: the ignore list is `health.go:274-282`; registration and the `NOT_SUPPORTED` case are `:121-139`. `GetSupportedEventTypes` failing also marks the device unhealthy (`:121-127`). FE-K8S-2 MUST check that it succeeds.

### FE-R14 (§19) Test additions
FE-LOG-1 (FE-R2), FE-ISO-5 (FE-R4), FE-ISO-6 (FE-R5), FE-OBJ-4 (FE-R6), FE-MEM-8 (FE-R7), and extended FE-RST-6 (FE-R8), FE-EV-3 (FE-R9), FE-MEM-6 (FE-R3: `PAGE_KIND_OVERRIDE`, `kindOverride` ignored, `NVOS46` DEFER cleared on the wire, length 0 refused). Also:
- **FE-EV-6:** an event object on (subdevice, 37) sends no message. A scripted `EV_CHANNEL_ERROR` reaches every RC_ERROR listener of every client exactly once. The scripted device never receives notify index 37 in `EVENT_ALLOC` or in `EVENT_SET_NOTIFICATION`.
- **FE-UVM-5 (G2 at the guest):** sweep every UVM ioctl of §11.2 with valid and random arguments. Every message the UVM node causes is `RM_ALLOC`, `RM_FREE`, `MEM_DESCRIBE`, `MAP_GPU_VA` or `UNMAP_GPU_VA`. Every `MEM_DESCRIBE` address is one the frontend obtained from the DMA API for pages it allocated or pinned. No message carries a page-directory address.

### FE-R15 (§21) OPEN items: classification
| ID | Class | Note |
|---|---|---|
| OPEN-FE-1 | **Closed** 2026-12-06 | FE-R1 |
| OPEN-FE-2 | Harness (§18 logging in L2), then silicon | Dynamic parallelism needs real execution |
| OPEN-FE-3 | Harness | FE-STOCK-1/2 |
| OPEN-FE-4 | Harness | |
| OPEN-FE-5 | **Upstream / public source**, then harness conformance | Varying payloads is ruled out (FE-R2). Path: a clean author reads NVIDIA's MIT `open-gpu-kernel-modules` RM source or NVIDIA's public docs for the RC_ERROR notification payload, writes the encoding into the spec, and FE-K8S-2 checks it against stock NVML in L2. If no public source exists, v1 keeps Xid events "not supported" (`RegisterEvents` → `NOT_SUPPORTED`; the plugin logs "too old" and keeps the device healthy, `health.go:132-133`) |
| OPEN-FE-6 | Harness | |
| OPEN-FE-7 | Harness | |
| OPEN-FE-8 | Harness | |
| OPEN-FE-9 | Harness, then silicon | Reliance on zeroed VRAM shows only in real results |
| OPEN-FE-10 | Harness | v1 closed by denial (FE-R3); growth only if logging shows use |
| OPEN-FE-11 | Harness, then silicon | |
| OPEN-FE-12 | **Closed** 2026-12-06: passive logging only, never vary answers | FE-R2 |
| OPEN-FE-13 | Implementer check, proven by the harness build (`make modules` for the guest kernels, §19.4) | |
| OPEN-FE-14 (new) | Harness | `NVOS46.length` size vs limit; FE-R3 |
| OPEN-FE-15 (new) | Harness | VA-space flags from libcuda; FE-R12 |
| nvpv OPEN-4 | Silicon (C-SUB-1), **blocking** if a kick is needed | [nvpv R-20] |
| nvpv OPEN-6 | Harness, then silicon | |
| nvpv OPEN-8 | Decision at M1 | |
| nvpv OPEN-9 | Harness, then silicon | Reworded by [nvpv R-24]: does libcuda accept the frontend's own non-fault-capable UVM node? FE-UVM-3 |
| nvpv OPEN-10 | Follow-up spec + silicon | |

### Reviewer's verification of existing content (no change needed)
- Every OS escape number of §5.1 (`nv-ioctl-numbers.h:30-42`) and RM escape number of §5.2 (`nv_escape.h:27-53`).
- Struct sizes recomputed from `nvos.h`: NVOS00 16, NVOS21 32, NVOS64 48, NVOS54 32, NVOS55 28, NVOS41 16, NVOS46 64, NVOS02/33 with fd 56.
- Major 195 and control minor 255 (`nv-chardev-numbers.h:29, 40`). `NV_ESC_IOCTL_XFER_CMD` = 211.
- `NV2080_NOTIFIERS_RC_ERROR` = 37. Every `ROBUST_CHANNEL_*` value of §10.5 (`nverror.h:37-85`, CE/NVENC index macros `:170-255`).
- Root aliases 0x0001/0x0041 (`nvos.h:169-184`). FINN, `IRQL_RAISED` and `LOCK_BYPASS` flag values. 0x57 = `NV_ERR_OBJECT_NOT_FOUND`. `RUSD_TIMESTAMP_*` (`cl00de.h:37-38`). The `NV0005` `notifyIndex` layout (`cl0005.h`).
- Every UVM ioctl name of §11.2 exists in `uvm_ioctl.h`/`uvm_linux_ioctl.h`. Every control name of §7.2/§7.4 exists in `ctrl/`.
- The `uvm.h:445-448` and `nv_uvm_interface.h:664-677` statements behind §11.1 are quoted correctly. The §11.1 finding is sound: a guest-supplied page-directory physical address would break G2.
- `rm_abi` for 580.178.04 = `0x2442C804`. The UUID test vector matches [nvpv §9.3].
- The device-plugin claims of §10.5/§12.1 match `health.go` at `df9a2c9` (line numbers corrected in FE-R13).
- No closed-binary label, offset or stock-driver observation appears in the spec.
