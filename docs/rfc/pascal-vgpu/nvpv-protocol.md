# nvpv: GPU paravirtualisation protocol, version 1.0 (specification)

Status: RFC. Reviewed by a third-party clean-room reviewer (2026-12-06): approve with changes. The "Review edits" sections at the end are normative and override any earlier text they name. A second review against the guest frontend (2026-12-07) added edits R-20..R-24, also normative. R-25 is a proposal that has not been reviewed yet.
Companion spec: [`mdev-host.md`](mdev-host.md) (the host device that implements this protocol). Overview and provenance: [`README.md`](README.md).

Clean-room statement: this document is written only from the public sources listed in §20 and from our own design. It contains no information derived from NVIDIA binaries, disassembly, decompiler output, traces of the stock driver, or NVIDIA's vGPU guest/host protocol. Where a public source was not enough, the item is marked **OPEN** and listed in §19. Implementers must not resolve an OPEN item from sources outside the clean-room rules (see the README).

Keywords MUST, MUST NOT, SHOULD, MAY are used as in RFC 2119.

---

## 1. Scope and roles

nvpv lets a virtual machine use a slice of a physical NVIDIA GPU that the host owns. The guest never touches GPU registers. It sends **RM object operations** (allocate, free, control, map) to the host. The host executes them on its own RM (resource manager, nvdriver's `nvidia_rs`) inside a namespace that belongs only to that VM. Work submission bypasses the host: the guest writes pushbuffers in memory that the GPU reads, and writes `GPPut` into a per-channel page mapped directly into the guest.

| Term | Meaning |
|---|---|
| Device | The host side: an mdev (VFIO mediated device) in `nvidia_rs` that presents a virtio-pci device to QEMU. One device = one **slice**. |
| Driver / frontend | The guest side: `nvidia_rs` in frontend mode, bound as a virtio driver. |
| Slice | The set of host resources owned by one device: an RM client namespace, a VRAM partition, a BAR1 window, channel slots, pinned-memory budget, scheduling weight. |
| RM object | An object of an RM class as defined in NVIDIA's MIT-licensed `open-gpu-kernel-modules` headers (`src/common/sdk/nvidia/inc/class/cl*.h`). |
| RM control | A command on an RM object (`ctrl/ctrl*.h`), identified by a 32-bit command number. |
| GPA | Guest physical address. In this spec, every address the driver puts in a message is a **device-visible address** in the sense of `VIRTIO_F_ACCESS_PLATFORM` (equal to GPA when the VM has no vIOMMU). |
| Host RM | nvdriver's RM running on the hypervisor and owning the physical GPU. |

nvpv is transport-neutral in its message layer (§8-§12). Version 1 defines exactly one transport: virtio over PCI (§2-§7).

## 2. PCI identity

### 2.1 Why virtio

nvpv is a virtio device type. This gives a standard, published transport (virtqueues, feature negotiation, reset, MSI-X, shared-memory regions) and a mature guest core (Linux `drivers/virtio/`). It also gives a vendor-neutral PCI identity: OASIS allocates virtio device IDs to anyone, free, through a public process (virtio spec, chapter "Creating New Device Types", section "What Device Number?"). NVIDIA's PCI vendor ID MUST NOT be used (impersonation). A PCI-SIG vendor ID is not needed.

### 2.2 Identity values

| Field | Value | Source / rule |
|---|---|---|
| Vendor ID | `0x1AF4` | virtio spec, "PCI Device Discovery": devices MUST have vendor ID 0x1AF4 |
| Device ID | `0x1040 + NVPV_VIRTIO_ID` | same section; non-transitional (modern-only) device |
| Revision ID | `0x01` | non-transitional devices use revision 1 or higher; drivers MUST match any revision |
| Subsystem vendor ID | `0x1AF4` | drivers MAY ignore |
| Subsystem device ID | `0x0040` | virtio: non-transitional devices SHOULD use 0x40 or higher (Review edit R-1) |
| Class code | `0x030200` (display controller, 3D controller, prog-if 0) | Not VGA-compatible, so firmware and guest console never treat it as a display |
| Header type | 0 (endpoint), single function | |
| Interrupt pin | 1 (INTA#) | INTx is supported as a fallback (§6.3) |

### 2.3 The device ID request

Modern virtio-pci device IDs are limited to `0x1040..0x107F`, so only virtio IDs 0-63 are usable over PCI. At the time of writing, IDs up to 50 are allocated in the spec (`content.tex`, Device Types table) and Linux `include/uapi/linux/virtio_ids.h` additionally uses 37. Free PCI-expressible IDs: 51-63.

What we request (email to `virtio-comment@lists.linux.dev` after subscribing, per the spec):

> Subject: Request for a virtio device ID: GPU resource-manager paravirtualisation device ("nvpv")
>
> We request one device ID for a device that lets a guest allocate and control objects on a host-owned GPU through a published, versioned message protocol (allocate/free/control of driver objects, GPU virtual-address mapping of guest memory, asynchronous notifications), with work submission through a device-provided memory region. Two virtqueues (control, event), one shared memory region, device configuration space as defined in the attached draft. The protocol and a reference implementation are open source (MIT). We intend to submit a device-type chapter for the spec once the protocol has field experience. The device is not specific to one GPU vendor at the message-framing level; the object model in v1 targets NVIDIA's published RM API headers.

The request names the **lowest free ID at the time of sending** (expected: 52; ID 51 has a pending request, oasis-tcs/virtio-spec#249). It is sent once this spec has passed review; the review is done (Review edit R-2).

**Interim (before allocation):** the virtio spec says experimental drivers use 65535 and work backwards. 65535 cannot be expressed as a modern virtio-pci device ID (`0x1040 + id` must be ≤ `0x107F`). The interim value is therefore **`NVPV_VIRTIO_ID = 63` (device ID `0x107F`)**, the top of the PCI-expressible range ("work backwards" applied to the PCI range). Both sides MUST also check the 32-bit magic in device configuration (§5) and refuse to bind if it does not match, so a future collision with an allocated device 63 cannot bind the wrong driver. Switching to the allocated ID is a one-constant change on both sides and does not change the protocol version. Provisional ID 63 plus the magic guard is our decision for the interim. (**OPEN-1**, now only an upstream question: does the TC accept ID 63 for interim use over PCI, or prefer an early allocation?)

## 3. PCI configuration space and BARs

### 3.1 BAR map

| BAR | Type | Size | mmap by QEMU | Purpose |
|---|---|---|---|---|
| BAR0 | 32-bit memory, non-prefetchable | 64 KiB | No (every access traps to the host) | virtio structures, MSI-X table and PBA |
| BAR1 | unused (size 0) | | | |
| BAR2/3 | 64-bit memory, non-prefetchable | next power of two ≥ `submit_slots × 4096`, minimum 4 KiB | Yes, direct (not trapped) | **Submit aperture**: one 4 KiB page per channel slot (§10.6) |
| BAR4/5 | 64-bit memory, prefetchable | next power of two ≥ `vram_window_bytes` | Yes, direct (not trapped) | **VRAM window**: virtio shared memory region `shmid = 1` (§10.5) |
| ROM | none | | | |

### 3.2 BAR0 layout

| Offset | Length | Content |
|---|---|---|
| `0x0000` | `0x40` used of `0x1000` | `struct virtio_pci_modern_common_cfg` (Linux `include/uapi/linux/virtio_pci.h`). Fields after `queue_used_hi`: `queue_notify_data` and `queue_reset` read 0 (features not offered); `admin_queue_index`/`admin_queue_num` read 0 |
| `0x1000` | 1 of `0x1000` | ISR status (read-to-clear), §6.3 |
| `0x2000` | `0x100` of `0x1000` | nvpv device configuration (§5) |
| `0x3000` | 8 of `0x1000` | Notify: `notify_off_multiplier = 4`, `queue_notify_off(q) = q`. Queue 0 at `0x3000`, queue 1 at `0x3004` |
| `0x4000` | `0x4000` | reserved: reads return 0, writes ignored |
| `0x8000` | `3 × 16` | MSI-X table (3 entries) |
| `0x9000` | 8 | MSI-X PBA |
| `0xA000` | to end | reserved: reads return 0, writes ignored |

Access rules for BAR0: 1-, 2- and 4-byte naturally aligned accesses MUST be supported. 8-byte accesses MAY be split by the host into two 4-byte accesses (low first). Unaligned or wider accesses read as all-ones and are ignored on write; they are counted (§16.4) but are not fatal.

### 3.3 Capability list (conventional config space, 256 bytes; extended space 4 KiB with an empty extended list)

| Offset | Capability | Content |
|---|---|---|
| `0x34` | Capabilities pointer | `0x40` |
| `0x40` | MSI-X (ID `0x11`) | Table size field = 2 (3 vectors); table BIR 0 offset `0x8000`; PBA BIR 0 offset `0x9000` |
| `0x50` | Vendor (`0x09`), `struct virtio_pci_cap`, `cfg_type = 1` COMMON_CFG | bar 0, offset `0x0000`, length `0x1000` |
| `0x60` | Vendor, `struct virtio_pci_notify_cap`, `cfg_type = 2` NOTIFY_CFG | bar 0, offset `0x3000`, length `0x1000`, `notify_off_multiplier = 4` |
| `0x74` | Vendor, `cfg_type = 3` ISR_CFG | bar 0, offset `0x1000`, length `0x1000` |
| `0x84` | Vendor, `cfg_type = 4` DEVICE_CFG | bar 0, offset `0x2000`, length `0x1000` |
| `0x94` | Vendor, `struct virtio_pci_cap64`, `cfg_type = 8` SHARED_MEMORY_CFG | `id = 1`, bar 4, offset 0, length = `vram_window_bytes` |
| `0xAC` | Vendor, `struct virtio_pci_cfg_cap`, `cfg_type = 5` PCI_CFG | The virtio-mandated config-space access window; MUST be implemented (read/write through to BAR0 structures) |
| `0xC0` | PCI Express (ID `0x10`), version 2, device/port type Endpoint | Static: no FLR, no ASPM, link fields report the link of the physical GPU as read at slice creation; slot fields 0 |

The submit aperture (BAR2) is **not** described by a virtio capability. Its location is given in device configuration (§5). Reason: the virtio spec says shared memory regions "MUST NOT expose shared memory regions which are used to control the operation of the device"; the submit pages control GPU channels, so we do not label them as shared memory. (**OPEN-2**: ask the TC whether a vendor capability, `cfg_type = 9`, is the preferred way to describe such a region.)

The PCI Express capability exists so that QEMU on a q35 machine with `pcie=1` sees a proper endpoint. (**OPEN-3**: verify with the QEMU harness that q35 `pcie=0` and `pcie=1` and i440fx all enumerate the device; drop the capability if any of them fails with it present.)

Command register: Memory Space and Bus Master bits are writable. While Memory Space is 0, BAR accesses through the trapped path read all-ones; mmapped BARs are unaffected (QEMU controls their mapping into the guest). Bus Master gates nothing on the host (the device does not DMA autonomously except to guest-posted buffers), but the driver MUST set it, as for any virtio-pci device.

## 4. Feature bits

### 4.1 Transport and ring features

| Bit | Name | Device offers | Driver |
|---|---|---|---|
| 32 | `VIRTIO_F_VERSION_1` | MUST | MUST accept |
| 33 | `VIRTIO_F_ACCESS_PLATFORM` | MUST | MUST accept; the driver uses the platform DMA API for every address it sends |
| 28 | `VIRTIO_RING_F_INDIRECT_DESC` | MUST | MAY accept |
| 29 | `VIRTIO_RING_F_EVENT_IDX` | MUST | MAY accept |
| 34 | `VIRTIO_F_RING_PACKED` | MUST NOT (v1) | |
| 35 | `VIRTIO_F_IN_ORDER` | MUST NOT (v1) | |
| 24, 27, 36-41 | others | MUST NOT | |

A driver that does not accept `VERSION_1` and `ACCESS_PLATFORM` MUST NOT set `FEATURES_OK`; the device then fails `FEATURES_OK` (the bit does not stick) as the virtio spec prescribes.

### 4.2 Device-specific feature bits (range 0-23)

| Bit | Name | Meaning when negotiated |
|---|---|---|
| 0 | `NVPV_F_COMPUTE` | Compute and copy-engine classes are exposed (§12). Offered by every v1 profile |
| 1 | `NVPV_F_VIDEO` | Video encoder/decoder classes are exposed |
| 2 | `NVPV_F_GRAPHICS` | 3D class exposed. **Not offered by v1 hosts** |
| 3 | `NVPV_F_DUP_OBJECT` | `RM_DUP_OBJECT` message available |
| 4 | `NVPV_F_TELEMETRY` | `QUERY_TELEMETRY` message available |
| 5 | `NVPV_F_SUBMIT_KICK` | `CHANNEL_KICK` message exists and MUST be used after each `GPPut` update (§10.6). Offered only if the host needs it (**OPEN-4**) |
| 6-23 | reserved | Device MUST NOT offer; driver MUST NOT accept |

Feature bits decide which messages exist. Values and limits are reported in device configuration (§5) and in the HELLO reply (§9.1).

## 5. Device configuration (BAR0 `0x2000`, little-endian, read-only to the driver)

```c
struct nvpv_config {                 /* offset */
    le32 magic;                      /* 0x00  0x5650564E: bytes "NVPV" */
    le16 proto_major_max;            /* 0x04  1 */
    le16 proto_minor_max;            /* 0x06  0 */
    le32 max_req_bytes;              /* 0x08  max device-readable bytes of one request chain (v1 host: 65536; min 4096) */
    le32 max_resp_bytes;             /* 0x0C  max device-writable bytes the device will write (v1 host: 65536; min 4096) */
    le32 submit_bar;                 /* 0x10  2 */
    le32 submit_slot_bytes;          /* 0x14  4096 */
    le32 submit_slots;               /* 0x18  channel slots in the submit aperture */
    le32 vram_window_shmid;          /* 0x1C  1 */
    le64 vram_quota_bytes;           /* 0x20  slice VRAM quota */
    le64 vram_window_bytes;          /* 0x28  usable bytes of the VRAM window */
    le32 slice_state;                /* 0x30  enum nvpv_slice_state, §7.2 (informational) */
    le32 last_fatal;                 /* 0x34  nvpv_err code of the last DEVICE_NEEDS_RESET cause, 0 if none */
    u8   mdev_uuid[16];              /* 0x38  RFC 4122 byte order */
    u8   profile[16];                /* 0x48  ASCII, NUL-padded, e.g. "3g" */
};                                   /* size 0x58; bytes 0x58..0xFF read 0 */
```

`config_generation` (common cfg) MUST increment whenever `slice_state` or `last_fatal` changes. A configuration-change interrupt (§6) MUST follow such a change. All other fields are constant for the life of the device.

A driver MUST read `magic` before setting `FEATURES_OK`; on mismatch it MUST set `FAILED` and not bind. (The Linux virtio core sets `DRIVER` before any driver callback runs, so "before `DRIVER`" is not implementable; the check goes in the driver's `validate` callback. Review edit R-4.)

## 6. Virtqueues and interrupts

### 6.1 Queues

| Index | Name | Direction | Max size (device reports) |
|---|---|---|---|
| 0 | controlq | driver → device requests, each with a device-writable response area | 256 |
| 1 | eventq | device → driver; driver posts empty device-writable buffers | 256 |

`num_queues` = 2. The driver MAY set smaller power-of-two sizes. Split rings only (v1).

### 6.2 Doorbell

The doorbell for control messages is the virtio notify write (BAR0 `0x3000 + 4 × q`, value = queue index). Every notify traps to the host. The driver SHOULD batch: add several request chains, then notify once. With `EVENT_IDX`, the device publishes `avail_event` so the driver can skip notifies while the device is already draining.

Work submission does **not** use this doorbell (§10.6).

### 6.3 Interrupts

- **MSI-X (preferred):** 3 vectors. The driver assigns vectors through `msix_config` and `queue_msix_vector` as in the virtio-pci spec. Recommended: vector 0 configuration change, 1 controlq, 2 eventq. `VIRTIO_MSI_NO_VECTOR` (0xFFFF) is honoured (no interrupt for that source).
- **INTx fallback:** if MSI-X is disabled, the device raises INTA# and sets ISR bit 0 (queue interrupt) or bit 1 (configuration change). Reading ISR returns and clears it and deasserts the line.
- Interrupt suppression follows the ring rules (`VIRTQ_AVAIL_F_NO_INTERRUPT` or `used_event` with `EVENT_IDX`).

## 7. Lifecycle

### 7.1 Driver initialisation (virtio "Device Initialization", plus nvpv steps)

1. Reset (write 0 to `device_status`; wait until it reads 0, §14.1).
2. Set `ACKNOWLEDGE`, then `DRIVER`.
3. Read `magic`, `proto_major_max` (read-only config access before `FEATURES_OK` is allowed by the virtio spec). If magic is wrong or `proto_major_max` < the driver's minimum major, set `FAILED`.
4. Negotiate features (§4). Set `FEATURES_OK`; re-read it; if clear, set `FAILED`.
5. Set up queues 0 and 1, MSI-X vectors.
6. Set `DRIVER_OK`.
7. Post eventq buffers (at least 16, each ≥ 64 bytes, device-writable).
8. Send `HELLO` (§9.1). Until `HELLO` succeeds, every other request completes with `NVPV_E_STATE`.

### 7.2 Device states

```
enum nvpv_slice_state {
    NVPV_SLICE_RESET       = 0,  /* device_status == 0, no objects */
    NVPV_SLICE_CONFIGURING = 1,  /* ACKNOWLEDGE..FEATURES_OK set, not DRIVER_OK */
    NVPV_SLICE_LIVE        = 2,  /* DRIVER_OK, HELLO not yet successful */
    NVPV_SLICE_NEGOTIATED  = 3,  /* HELLO successful: full message set available */
    NVPV_SLICE_FAILED      = 4,  /* DEVICE_NEEDS_RESET set; only reset leaves this state */
    NVPV_SLICE_RESETTING   = 5,  /* reset in progress (device_status still non-zero) */
};
```

| From | Event | To | Device actions |
|---|---|---|---|
| RESET | driver sets ACKNOWLEDGE | CONFIGURING | |
| CONFIGURING | `FEATURES_OK` with acceptable features | CONFIGURING | bit sticks |
| CONFIGURING | `FEATURES_OK` with unacceptable features | CONFIGURING | bit does not stick |
| CONFIGURING | `DRIVER_OK` | LIVE | start consuming queues |
| LIVE | `HELLO` succeeds | NEGOTIATED | |
| LIVE | `HELLO` fails | LIVE | driver may retry with other parameters |
| LIVE, NEGOTIATED | transport violation (§13.3) or host-side slice failure (§13.4) | FAILED | set `DEVICE_NEEDS_RESET`, config interrupt, complete all queued requests with `NVPV_E_RESET` (best effort; §13.3) |
| any but RESET | driver writes 0 to `device_status` | RESETTING | §14.1 teardown |
| any but RESET | host-side `VFIO_DEVICE_RESET` / close | RESETTING | §14.2 |
| RESETTING | teardown complete | RESET | `device_status` reads 0 |

A second `HELLO` in NEGOTIATED completes with `NVPV_E_STATE` and changes nothing.

## 8. Message framing

### 8.1 Request chains (controlq)

Each request is one descriptor chain: first the device-readable part (header + payload), then the device-writable part (response). Descriptor boundaries are not significant: the device gathers the readable bytes into one contiguous host buffer and scatters the response into the writable descriptors.

```c
struct nvpv_req_hdr {        /* 16 bytes */
    le16 type;               /* enum nvpv_msg_type */
    le16 flags;              /* 0 in v1; non-zero → NVPV_E_INVAL */
    le32 payload_len;        /* bytes following this header */
    le64 tag;                /* opaque, echoed in the response */
};

struct nvpv_resp_hdr {       /* 24 bytes */
    le16 type;               /* request type | 0x4000 */
    le16 flags;              /* 0 */
    le32 payload_len;        /* bytes following this header that the device wrote */
    le64 tag;                /* copied from the request */
    le32 nv_status;          /* NV_STATUS value (open-gpu-kernel-modules nvstatuscodes.h); NV_OK = 0 */
    le32 nvpv_err;           /* enum nvpv_err, §13.1; 0 on success */
};
```

Rules:
- `16 + payload_len` MUST equal the total readable length of the chain. Mismatch → `NVPV_E_PROTO`.
- The readable length MUST be ≤ `max_req_bytes`; the writable length MUST be ≥ 24 and ≤ `max_resp_bytes` (larger writable areas are allowed; the device writes at most `max_resp_bytes`).
- The used-ring `len` equals `24 + resp.payload_len`.
- Each message type defines its response payload. On any error, `payload_len` is 0 unless the type says otherwise.
- All integers little-endian. All structs packed with natural alignment as written (every field is at an offset that is a multiple of its size; explicit `rsvd` fields fill gaps). Reserved fields MUST be 0 on send and are checked by the device (`NVPV_E_INVAL`).

### 8.2 Execution order

- The device executes requests of one slice **strictly in avail-ring order, one at a time**. A request's effects are complete before the next request starts.
- The device places each chain on the used ring when its execution finishes, so used order equals avail order.
- The driver MAY pipeline any number of requests up to the queue size, including dependent ones (allocate parent, then child).
- `tag` lets the driver match responses; the device does not interpret it. Duplicate tags are allowed.

### 8.3 Events (eventq)

The driver keeps the eventq stocked with device-writable buffers of at least 64 bytes. The device writes one event per buffer:

```c
struct nvpv_event {          /* 64 bytes */
    le16 type;               /* enum nvpv_event_type */
    le16 flags;              /* 0 */
    le32 seq;                /* per-slice event counter, starts at 0 after reset, wraps */
    le64 host_time_ns;       /* host CLOCK_MONOTONIC; informational only */
    u8   body[48];           /* type-specific, zero-filled */
};
```

If the eventq has no buffer, the device queues events in a per-slice FIFO of 1024 entries. When that overflows, it drops new events, counts them, and as soon as a buffer is available delivers `EV_OVERFLOW{dropped}` before any later event. §11.3 says what the driver must do on overflow.

### 8.4 Message type numbers

| Type | Name | Feature |
|---|---|---|
| `0x0001` | `HELLO` | always |
| `0x0002` | `PING` | always |
| `0x0100` | `RM_ALLOC` | always |
| `0x0101` | `RM_FREE` | always |
| `0x0102` | `RM_CONTROL` | always |
| `0x0103` | `RM_DUP_OBJECT` | `NVPV_F_DUP_OBJECT` |
| `0x0200` | `MEM_DESCRIBE` | always |
| `0x0201` | `MAP_GPU_VA` | always |
| `0x0202` | `UNMAP_GPU_VA` | always |
| `0x0203` | `MAP_CPU` | always |
| `0x0204` | `UNMAP_CPU` | always |
| `0x0300` | `EVENT_ALLOC` | always |
| `0x0400` | `QUERY_TELEMETRY` | `NVPV_F_TELEMETRY` |
| `0x0500` | `CHANNEL_KICK` | `NVPV_F_SUBMIT_KICK` |

Unknown type, or a type whose feature was not negotiated → `NVPV_E_TYPE`, `nv_status = NV_ERR_NOT_SUPPORTED`.

Events: `0x8001 EV_NOTIFY`, `0x8002 EV_CHANNEL_ERROR`, `0x8003 EV_OVERFLOW`, `0x8004 EV_SLICE_STATE`, `0x8005 EV_MEM_REVOKED`. The driver MUST ignore event types it does not know (forward compatibility, §15).

## 9. Session messages

### 9.1 HELLO

Request payload:

```c
struct nvpv_hello_req {
    le16 proto_major;        /* driver's chosen major: 1 */
    le16 proto_minor;        /* highest minor the driver understands */
    le32 flags;              /* 0 */
    le32 guest_page_size;    /* MUST be 4096 in v1 */
    le32 rm_abi_count;       /* 1..8 */
    u8   frontend_id[32];    /* ASCII, NUL-padded, informational (logged, sanitised) */
    le32 rm_abi[];           /* rm_abi_count entries, preferred first */
};
```

`rm_abi` identifies the RM parameter-structure layout the driver was built against: the `open-gpu-kernel-modules` release whose headers define every RM params struct. Encoding: `(major << 20) | (minor << 10) | patch`, e.g. release 580.105.08 → `0x2441A408`. Each field must fit (major < 4096, minor and patch < 1024).

Response payload (`nvpv_caps`):

```c
struct nvpv_caps {
    le16 proto_major;        /* = request major */
    le16 proto_minor;        /* min(request minor, device minor) */
    le32 rm_abi;             /* the one entry of the request the device selected */
    le32 cap_flags;          /* NVPV_CAP_*, below */
    le32 rsvd0;
    u8   gpu_uuid[16];       /* slice GPU UUID, §9.3 */
    u8   mdev_uuid[16];
    le16 pci_vendor;         /* physical GPU identity as host RM reports it (e.g. 0x10DE) */
    le16 pci_device;         /* e.g. 0x1B06 */
    le16 pci_subsys_vendor;
    le16 pci_subsys_device;
    le32 arch;               /* from host RM's NV2080_CTRL_CMD_MC_GET_ARCH_INFO */
    le32 impl;
    le32 revision;
    le32 rsvd1;
    le64 vram_quota_bytes;
    le64 vram_window_bytes;
    le64 max_pinned_bytes;
    le32 submit_slots;
    le32 max_clients;
    le32 max_objects;        /* all RM objects of the slice, every class */
    le32 max_vaspaces;
    le32 max_channels;       /* ≤ submit_slots */
    le32 max_tsgs;
    le32 max_events;
    le32 max_sg_entries;     /* per MEM_DESCRIBE */
    le32 max_params_size;    /* per RM_ALLOC / RM_CONTROL params block */
    le32 num_classes;
    le32 num_engines;
    le32 classes[num_classes];                         /* ascending */
    struct { le32 engine_type; le32 flags; } engines[num_engines];
};
```

`cap_flags`: bit 0 `NVPV_CAP_NO_REPLAYABLE_FAULTS` (always set in v1: the guest must report no replayable faults and no access counters to its UVM layer), bit 1 `NVPV_CAP_VRAM_SCRUBBED` (always set: the slice partition was scrubbed before handover), others reserved 0.

`engine_type` values are RM engine-type identifiers as returned by `NV2080_CTRL_CMD_GPU_GET_ENGINES_V2` on the host, filtered to the engines whose classes are exposed.

Errors: unknown major → `NVPV_E_VERSION`; no acceptable `rm_abi` → `NVPV_E_ABI`; `guest_page_size ≠ 4096` → `NVPV_E_INVAL`.

Test vector (HELLO request, major 1 minor 0, page 4096, one ABI `0x2441A408`, frontend id `nvidia_rs-fe`, tag 1; 68 bytes):

```
01 00 00 00 34 00 00 00 01 00 00 00 00 00 00 00
01 00 00 00 00 00 00 00 00 10 00 00 01 00 00 00
6e 76 69 64 69 61 5f 72 73 2d 66 65 00 00 00 00
00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
08 a4 41 24
```

### 9.2 PING

Empty payload both ways. Liveness and latency probe; allowed in every state from LIVE on.

### 9.3 Slice GPU UUID

`gpu_uuid` = RFC 4122 version-5 UUID, SHA-1 over namespace `c3a60d81-03ec-4b47-a57b-2e161bc6b287` (fixed, nvpv-specific) followed by the 16 raw bytes of `mdev_uuid`. It is stable across reboots for a given mdev UUID and never equals the physical GPU's UUID.

Test vector: `mdev_uuid = 2f0b5c1e-7a3d-4e6b-9c2f-1d4a8b7e6f50` → `gpu_uuid = bbda6675-e1d0-5203-8959-2403e4ac67db`.

## 10. RM object and memory messages

Common rules for every message in this section:
- Handles are 32-bit values chosen by the driver. `(h_client, handle)` pairs are resolved **only** in the slice's namespace (§10.8). Handle 0 is invalid as a new-object handle.
- `params` blocks are copied once into a host buffer. `params_size` MUST equal the size the allowlist entry (§12) records for this class or command under the negotiated `rm_abi`, else `NVPV_E_INVAL` / `NV_ERR_INVALID_PARAM_STRUCT`. `params_size ≤ max_params_size`.
- Every field of a params struct is either **checked** (value constraints), **forced** (the host overwrites it), **translated** (a handle resolved in the slice namespace), or **passed**. The allowlist entry lists the treatment of every field; fields not listed are rejected if non-zero.
- Params structs that contain pointers (`NvP64`) are never forwarded as-is. If such a class or command is needed, its allowlist entry defines a flat replacement or it is denied.

### 10.1 RM_ALLOC

```c
struct nvpv_rm_alloc_req {
    le32 h_client;     /* for class NV01_ROOT (0x0000): the new client handle; MUST equal h_object */
    le32 h_parent;     /* for NV01_ROOT: 0 */
    le32 h_object;     /* new handle, unique within h_client (or among clients for NV01_ROOT) */
    le32 h_class;
    le32 params_size;
    le32 rsvd;         /* 0 */
    u8   params[params_size];
};
struct nvpv_rm_alloc_resp {   /* payload on NV_OK, and on RM failures that return params */
    le32 params_size;
    le32 rsvd;
    u8   params[params_size];  /* the params after execution (IN/OUT fields updated) */
};
```

Host procedure: (1) class is exposed for this slice (§12.1) else `NV_ERR_INVALID_CLASS`; (2) parent exists in the namespace and is a legal parent for the class; (3) per-slice object/client/channel/TSG/VA-space limits not exceeded, else `NVPV_E_QUOTA` + `NV_ERR_INSUFFICIENT_RESOURCES`; (4) params checked/forced/translated per allowlist; (5) any VRAM the allocation will consume, including implicit allocations (§10.4), is charged against quota before the RM call, else `NVPV_E_QUOTA` + `NV_ERR_NO_MEMORY`; (6) execute on the host RM under the slice's host client; (7) on failure, undo the charge; (8) record the object (guest handle → host object, class, parent, charged bytes).

Classes `NV01_MEMORY_SYSTEM` (`0x3E`), `NV01_MEMORY_SYSTEM_OS_DESCRIPTOR` (`0x71`), `NV01_EVENT` (`0x05`), `NV01_EVENT_OS_EVENT` (`0x79`), `NV01_EVENT_KERNEL_CALLBACK` (`0x78`) and `NV01_EVENT_KERNEL_CALLBACK_EX` (`0x7E`) MUST NOT be sent through `RM_ALLOC` (`NVPV_E_DENIED`). The driver expresses them with `MEM_DESCRIBE` (§10.3) and `EVENT_ALLOC` (§11.1).

### 10.2 RM_FREE, RM_CONTROL, RM_DUP_OBJECT

```c
struct nvpv_rm_free_req    { le32 h_client; le32 h_parent; le32 h_object; le32 rsvd; };
struct nvpv_rm_control_req { le32 h_client; le32 h_object; le32 cmd; le32 params_size; u8 params[]; };
struct nvpv_rm_control_resp{ le32 params_size; le32 rsvd; u8 params[]; };   /* like RM_ALLOC */
struct nvpv_rm_dup_req     { le32 h_client; le32 h_parent; le32 h_object;
                             le32 h_client_src; le32 h_object_src; le32 flags; };
```

- `RM_FREE` frees the object and all its descendants (RM semantics). Freeing a client handle frees the whole client. The host returns every charge of every freed object, unmaps any CPU mappings of freed memory (§10.5, revocation) and removes freed channels from the runlists before freeing their memory.
- `RM_CONTROL`: `(class of h_object, cmd)` MUST be on the allowlist with disposition FORWARD or SYNTH (§12.2), else `NVPV_E_DENIED` + `NV_ERR_NOT_SUPPORTED`.
- `RM_DUP_OBJECT`: both clients MUST belong to this slice. Only classes the allowlist marks `dup_ok` may be duplicated. `flags` MUST be 0 in v1.

### 10.3 MEM_DESCRIBE (guest system memory)

Creates a system-memory RM object backed by guest RAM. This replaces every RM path where a client hands the RM a user pointer or asks it to allocate system memory: the host never allocates system memory on a guest's behalf and never sees guest virtual addresses.

```c
struct nvpv_mem_describe_req {
    le32 h_client;
    le32 h_parent;        /* a device (NV01_DEVICE_0) of this client */
    le32 h_object;        /* new memory handle */
    le32 attr;            /* NVPV_MEM_ATTR_*: bits 0-1 CPU cache (0 cached, 1 uncached, 2 write-combined);
                             bit 2 GPU read-only; other bits 0 */
    le32 entry_count;     /* 1..max_sg_entries */
    le32 rsvd;
    struct { le64 addr; le64 len; } entries[entry_count];   /* device-visible addresses (§1) */
};
/* response payload on success: le64 total_bytes; */
```

Checks: each `addr` and `len` 4 KiB aligned; `len > 0`; `addr + len` does not overflow; total ≤ remaining pinned budget (`NVPV_E_QUOTA`). Overlap between entries of the same request → `NVPV_E_RANGE`. Every page MUST pin successfully through VFIO (the address must be mapped in the VM's DMA space), else `NVPV_E_RANGE` + `NV_ERR_INVALID_ADDRESS`, with no pages left pinned.

The object behaves like a system-memory RM object of the slice: it can be mapped into GPU VA spaces (`MAP_GPU_VA`) and used as a channel's pushbuffer or GPFIFO backing. It is never mappable through `MAP_CPU` (the guest already has CPU access to its own RAM).

Lifetime: until `RM_FREE`, device reset, or **revocation**: if the VMM removes any part of the range from the VM's DMA space (VFIO `dma_unmap` callback), the host immediately removes all GPU mappings of the whole object, waits for the GPU TLB invalidate to complete, unpins the pages, marks the object revoked (later uses fail with `NVPV_E_RANGE`) and posts `EV_MEM_REVOKED`. Channels that still reference the memory will fault and get `EV_CHANNEL_ERROR` (§13.2).

### 10.4 VRAM and quota

- The slice owns a VRAM **partition**: a contiguous physical range reserved when the slice was created (host spec §5). All VRAM allocations of the slice come from it: explicit (`NV01_MEMORY_LOCAL_USER`, `0x40`) and implicit (page tables of its VA spaces, channel instance memory, USERD, engine context buffers, event and notifier memory the host allocates for slice objects).
- `vram_quota_bytes` is the partition size. The quota is exhausted when the partition allocator cannot satisfy a request. Explicit allocations report the bytes actually consumed (rounding, alignment) through the returned params.
- VRAM allocation flags: **allowlist, not denylist** (Review edit R-7 lists the permitted `NVOS32_ALLOC_FLAGS_*` and the treatment of every `NV_MEMORY_ALLOCATION_PARAMS` field). Among the denied flags are `NVOS32_ALLOC_FLAGS_FIXED_ADDRESS_ALLOCATE`, `_PROTECTED`, `_WPR1`, `_WPR2`, `_EXTERNALLY_MANAGED`, `_SKIP_RESOURCE_ALLOC`, `_PERSISTENT_VIDMEM` and `_TURBO_CIPHER_ENCRYPTED`. Any `NVOS32_ATTR_LOCATION` other than VIDMEM is also denied. It forces `rangeLo`/`rangeHi` to the partition and `numaNode` to -1. Compression (`NVOS32_ATTR_COMPR` other than NONE) and ZCULL are rejected in v1 (comptag/ZCULL storage is a GPU-wide resource with no per-slice accounting yet: **OPEN-5**).
- Contents: the partition is scrubbed (zero-filled by the host) before the slice is handed to a guest and after it is released (host spec §5.4). Freed VRAM inside a live slice is not scrubbed between that slice's own allocations; this matches bare-metal RM behaviour within one process tree and leaks nothing across slices.

### 10.5 MAP_CPU / UNMAP_CPU (VRAM window and submit aperture)

```c
struct nvpv_map_cpu_req {
    le32 h_client;
    le32 h_device;
    le32 h_object;     /* a VRAM memory object (class 0x40) or a channel (GPFIFO class) of this slice */
    le32 flags;        /* bit 0: read-only; others 0 */
    le64 offset;       /* VRAM object: page-aligned offset; channel: 0 */
    le64 length;       /* VRAM object: page-aligned, > 0; channel: 4096 */
};
struct nvpv_map_cpu_resp {
    le32 aperture;     /* 1 = VRAM window (BAR4 / shmid 1), 2 = submit aperture (BAR2) */
    le32 rsvd;
    le64 aperture_offset;
    le64 aperture_length;
};
struct nvpv_unmap_cpu_req { le32 h_client; le32 h_device; le32 h_object; le32 aperture; le64 aperture_offset; };
```

VRAM objects: the host allocates `length` bytes of the slice's BAR1 window (first fit, 64 KiB granularity), points that window range at the object's pages, and returns the offset in BAR4. Window full → `NVPV_E_QUOTA` + `NV_ERR_INSUFFICIENT_RESOURCES`. The driver maps `BAR4 + aperture_offset` into the guest process. BAR4 is prefetchable; the driver MAY map it write-combined.

Unmapped window ranges (never mapped, or after `UNMAP_CPU`, or after reset) are backed by a slice-private scratch page: reads return its contents, writes land in it. A guest can never reach another slice's or the host's memory through BAR4, and a stray access never crashes the VM.

`UNMAP_CPU` and every revocation (free, reset) MUST make the old window pages unreachable from the guest **before** the backing VRAM can be reused: the host invalidates the CPU mappings (QEMU's mapping of the BAR, and through it KVM's) and only then retargets the BAR1 range.

### 10.6 Channels and the submit aperture

- A GPFIFO channel allocation (e.g. `PASCAL_CHANNEL_GPFIFO_A`, `0xC06F`) is assigned a free **slot** `s` in `[0, submit_slots)`. The host places the channel's USERD so that the USERD control structure starts at **offset 0 of slot page `s`**, and no other slice's (or the host's) data shares that 4 KiB page.
- The guest obtains the page with `MAP_CPU(h_object = channel)` → `aperture = 2`, `aperture_offset = s × 4096`, `aperture_length = 4096`.
- The layout of the control structure is the public `Nvc06fControl` (`clc06f.h`): the guest writes `GPPut` (offset `0x8C`) and reads `GPGet` (offset `0x88`).
- The driver MUST map BAR2 pages uncached.
- If `NVPV_F_SUBMIT_KICK` was negotiated, the driver sends `CHANNEL_KICK{h_client, h_channel}` after updating `GPPut`; the host performs whatever host-side action makes the GPU notice the update. Whether Pascal needs any such action beyond the `GPPut` write is **OPEN-4**; it must be settled from nvdriver's own bare-metal submission path and public documentation, not by observing the stock driver.
- Channel allocation params (`NV_CHANNEL_ALLOC_PARAMS`, `alloc_channel.h`): `hObjectError`, `hObjectEccError`, `hContextShare`, `hVASpace` translated; `hObjectBuffer` must be 0; `gpFifoOffset`/`gpFifoEntries` checked (GPFIFO lies in a VA range of this channel's VA space; entries a power of two within the host maximum); `engineType` must be an exposed engine; `subDeviceId` 0; `hUserdMemory[]` and `userdOffset[]` MUST be 0 (the host always places USERD, as above); `instanceMem`, `userdMem`, `ramfcMem`, `mthdbufMem`, `errorNotifierMem`, `eccErrorNotifierMem`, `hPhysChannelGroup`, `internalFlags`, `ProcessID`, `SubProcessID`, the IV/nonce arrays and `tpcConfigID` MUST be 0; `flags` checked against the allowlist's permitted flag fields. `NVOS04_FLAGS_PRIVILEGED_CHANNEL` MUST be FALSE. `hHandleVASpace` and `cid` also need treatments (Review edit R-8).

### 10.7 MAP_GPU_VA / UNMAP_GPU_VA

```c
struct nvpv_map_gpu_va_req {
    le32 h_client;
    le32 h_device;
    le32 h_dma;        /* virtual-memory object (NV01_MEMORY_VIRTUAL 0x70 / NV50_MEMORY_VIRTUAL 0x50A0) or VA space */
    le32 h_memory;     /* VRAM object or MEM_DESCRIBE object of this slice */
    le64 offset;       /* into h_memory, page aligned */
    le64 length;       /* page aligned, > 0, offset + length ≤ size of h_memory */
    le32 flags;        /* NVOS46-style flags, filtered by the allowlist */
    le32 rsvd;
    le64 dma_offset;   /* in: fixed VA if the fixed-offset flag is set; out: VA */
};
/* response payload: le64 dma_offset; */
struct nvpv_unmap_gpu_va_req { le32 h_client; le32 h_device; le32 h_dma; le32 h_memory; le64 dma_offset; le32 flags; le32 rsvd; };
```

The guest never writes page tables. The host checks that `h_memory` and `h_dma` belong to the slice, that the range fits, that a fixed VA lies inside the VA object's range and outside every host-reserved range, and that the PTE kind is a non-compressed kind (v1). It then writes PTEs and invalidates the TLB. VA-space allocation params (`FERMI_VASPACE_A`, `0x90F1`) are filtered so that the guest cannot request externally-managed page directories or host-reserved PDE copying.

### 10.8 Namespace

- The host keeps, per slice, a table `(guest h_client, guest handle) → host object`. Guest clients map to host RM clients owned by the slice; each guest client is a separate host client.
- No message can name an object outside the slice: a handle that is not in the slice's table is `NVPV_E_HANDLE` + `NV_ERR_INVALID_OBJECT_HANDLE`, whether or not some other slice uses the same number.
- Host handles are never revealed to the guest. Params fields that the RM fills with handles or host addresses on output are translated back or zeroed (allowlist "output" treatment).

## 11. Events

### 11.1 EVENT_ALLOC

```c
struct nvpv_event_alloc_req {
    le32 h_client;
    le32 h_parent;        /* object the event attaches to: subdevice, channel, ... (allowlisted parents) */
    le32 h_object;        /* new event handle */
    le32 notify_index;    /* RM notifier index, plus RM event flag bits allowed by the allowlist */
    le64 cookie;          /* opaque, echoed in EV_NOTIFY */
};
```

The host creates a host-side event object on `h_parent` whose callback posts `EV_NOTIFY`. Arming (single-shot or repeat) uses the normal RM controls on the parent (e.g. `NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION`), forwarded through `RM_CONTROL`. Freed with `RM_FREE`.

### 11.2 Event bodies

| Event | Body (little-endian, offsets within `body`) |
|---|---|
| `EV_NOTIFY` | `0 le32 h_client; 4 le32 h_event; 8 le64 cookie; 16 le32 notify_index; 20 le32 info32; 24 le16 info16; 26 le16 rsvd; 28 le32 status` |
| `EV_CHANNEL_ERROR` | `0 le32 h_client; 4 le32 h_channel; 8 le32 h_tsg (0 if none); 12 le32 rc_type (§13.2); 16 le32 engine_type; 20 le32 nv_status; 24 le64 fault_va (0 if not an MMU fault); 32 le32 fault_access (0 read, 1 write, 2 atomic, 3 prefetch, 0xFFFFFFFF n/a); 36 le32 rsvd` |
| `EV_OVERFLOW` | `0 le32 dropped` |
| `EV_SLICE_STATE` | `0 le32 new_state (§7.2); 4 le32 reason (nvpv_err)` |
| `EV_MEM_REVOKED` | `0 le32 h_client; 4 le32 h_memory; 8 le64 addr; 16 le64 len` (the range the VMM removed) |

### 11.3 Overflow

On `EV_OVERFLOW` the driver MUST treat every allocated event as possibly signalled: it signals each guest-side event object once. Consumers of RM events already re-check the state they wait on (semaphores, notifiers) after waking, so a spurious wake is safe; a lost wake is not. (Whether stock 580 userspace tolerates spurious wakes on every event it uses is a test item, C-EV-5.)

## 12. Classes and controls

### 12.1 Exposed classes

For each slice: **exposed = allowlist(v1) ∩ host class list ∩ profile mask**. The host class list is what the host RM reports for the physical GPU (`NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2`). Nothing here assumes which encoder/decoder/compute class numbers a given chip has; the intersection decides.

Allowlist v1 (class names and numbers from `open-gpu-kernel-modules` `class/cl*.h`):

| Class | Number | Feature | Notes |
|---|---|---|---|
| `NV01_ROOT` | `0x0000` | always | client; process-name fields logged, process-ID field forced |
| `NV01_DEVICE_0` | `0x0080` | always | `deviceId` forced 0 |
| `NV20_SUBDEVICE_0` | `0x2080` | always | `subDeviceId` forced 0 |
| `NV01_MEMORY_LOCAL_USER` | `0x0040` | always | §10.4 |
| `NV01_MEMORY_VIRTUAL` | `0x0070` | always | VA reservation inside a slice VA space |
| `NV50_MEMORY_VIRTUAL` | `0x50A0` | always | as above |
| `FERMI_VASPACE_A` | `0x90F1` | always | §10.7 |
| `FERMI_CONTEXT_SHARE_A` | `0x9067` | always | only if in host class list |
| `KEPLER_CHANNEL_GROUP_A` | `0xA06C` | always | engine type must be exposed; TSG timeslice/interleave owned by the host scheduler |
| `PASCAL_CHANNEL_GPFIFO_A` | `0xC06F` | always | §10.6 |
| `PASCAL_DMA_COPY_A`, `PASCAL_DMA_COPY_B` | `0xC0B5`, `0xC1B5` | `COMPUTE` | |
| `PASCAL_COMPUTE_A`, `PASCAL_COMPUTE_B` | `0xC0C0`, `0xC1C0` | `COMPUTE` | |
| `NVC0B7/NVC1B7/NVC2B7_VIDEO_ENCODER` | `0xC0B7`, `0xC1B7`, `0xC2B7` | `VIDEO` | |
| `NVB0B0/NVB6B0/NVC1B0/NVC2B0_VIDEO_DECODER` | `0xB0B0`, `0xB6B0`, `0xC1B0`, `0xC2B0` | `VIDEO` | |
| `PASCAL_A`, `PASCAL_B` | `0xC097`, `0xC197` | `GRAPHICS` | not offered by v1 hosts |

Always denied (examples, not exhaustive; everything not listed is denied): debugger (`GT200_DEBUGGER` `0x83DE`), profilers (`GF100_PROFILER` `0x90CC`, `MAXWELL_PROFILER` `0xB0CC`), `NV50_THIRD_PARTY_P2P` (`0x503C`), `KEPLER_DEVICE_VGPU` (`0xA080`), all display classes, `NV9010_VBLANK_CALLBACK`, `NV01_CONTEXT_DMA` (`0x0002`), and the system-memory and event classes of §10.1 (which have their own messages).

### 12.2 Controls

Each allowlisted control has one disposition:

| Disposition | Meaning |
|---|---|
| LOCAL | The frontend answers from `nvpv_caps` without a message (identity, attach/probe lists). Never sent to the device; if sent, the device answers DENIED |
| FORWARD | Executed on the host RM under the slice client, with params checked/forced/translated |
| SYNTH | The host answers itself with slice-filtered values (e.g. VRAM size = quota, class list = exposed classes, engine list = exposed engines) |
| DENY | Not allowed: `NVPV_E_DENIED`, `NV_ERR_NOT_SUPPORTED` |

v1 starting set (names from `open-gpu-kernel-modules` `ctrl/` headers):

| Command | Disposition |
|---|---|
| `NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2` | SYNTH (exposed classes) |
| `NV0080_CTRL_CMD_FIFO_GET_CAPS_V2`, `NV0080_CTRL_CMD_FB_GET_CAPS_V2`, `NV0080_CTRL_CMD_HOST_GET_CAPS_V2` | FORWARD |
| `NV0080_CTRL_CMD_GPU_GET_CLASSLIST` (pointer-bearing, pre-V2 form) | DENY (frontend maps it to V2 locally) |
| `NV2080_CTRL_CMD_GPU_GET_INFO_V2` | SYNTH (per-index filter table in `allow.rs`) |
| `NV2080_CTRL_CMD_GPU_GET_ENGINES_V2`, `NV2080_CTRL_CMD_GPU_GET_ENGINE_CLASSLIST` | SYNTH (exposed only) |
| `NV2080_CTRL_CMD_FB_GET_INFO_V2` | SYNTH (sizes = quota; other indices filtered) |
| `NV2080_CTRL_CMD_MC_GET_ARCH_INFO`, `NV2080_CTRL_CMD_GPU_GET_NAME_STRING`, `NV2080_CTRL_CMD_GPU_GET_SHORT_NAME_STRING` | FORWARD (read-only) |
| `NV2080_CTRL_CMD_GPU_GET_GID_INFO`, `NV2080_CTRL_CMD_GPU_GET_ID` | SYNTH (slice UUID, §9.3) |
| `NV2080_CTRL_CMD_CE_GET_CAPS_V2`, `NV2080_CTRL_CMD_GR_GET_INFO_V2`, `NV2080_CTRL_CMD_GR_GET_CTX_BUFFER_SIZE`, `NV2080_CTRL_CMD_GR_GET_GPC_MASK`, `NV2080_CTRL_CMD_GR_GET_TPC_MASK`, `NV2080_CTRL_CMD_GR_GET_GLOBAL_SM_ORDER`, `NV2080_CTRL_CMD_BUS_GET_INFO_V2`, `NV2080_CTRL_CMD_FB_GET_GPU_CACHE_INFO` | FORWARD (read-only; BUS info filtered of host physical addresses) |
| `NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION` | FORWARD (handle-checked) |
| `NV2080_CTRL_CMD_GR_SET_CTXSW_PREEMPTION_MODE` | FORWARD, only for the slice's own channels; modes limited to those the host scheduler supports for isolation (compute: CILP or WFI; never a mode that disables preemption) |
| `NV2080_CTRL_CMD_RC_GET_ERROR_V2`, `NV2080_CTRL_CMD_RC_GET_WATCHDOG_INFO` | SYNTH (slice-local) |
| `NVA06C_CTRL_CMD_GPFIFO_SCHEDULE`, `NVA06C_CTRL_CMD_BIND`, `NVA06C_CTRL_CMD_PREEMPT`, `NVA06C_CTRL_CMD_GET_INFO` | FORWARD (own TSG) |
| `NVA06C_CTRL_CMD_SET_TIMESLICE`, `NVA06C_CTRL_CMD_SET_INTERLEAVE_LEVEL`, `NVA06C_CTRL_CMD_MAKE_REALTIME`, `NVA06F_CTRL_CMD_SET_INTERLEAVE_LEVEL` | DENY (host scheduler owns these; intra-slice priority is a v2 item) |
| `NVA06C_CTRL_CMD_GET_TIMESLICE`, `NVA06C_CTRL_CMD_GET_INTERLEAVE_LEVEL` | SYNTH (host-set values) |
| `NVA06F_CTRL_CMD_GPFIFO_SCHEDULE`, `NVA06F_CTRL_CMD_BIND`, `NVA06F_CTRL_CMD_STOP_CHANNEL`, `NVA06F_CTRL_CMD_SET_ERROR_NOTIFIER` | FORWARD (own channel) |
| `NV906F_CTRL_CMD_RESET_CHANNEL` | FORWARD (own channel; reason restricted to DEFAULT) |
| `NV906F_CTRL_CMD_GET_MMU_FAULT_INFO` | FORWARD (own channel) |
| `NV90F1_CTRL_CMD_VASPACE_GET_GMMU_FORMAT` | DENY (returns a host-kernel pointer) |
| `NV90F1_CTRL_CMD_VASPACE_GET_PAGE_LEVEL_INFO`, `_RESERVE_ENTRIES`, `_RELEASE_ENTRIES`, `_COPY_SERVER_RESERVED_PDES` | DENY (expose or manipulate host page-directory physical state) |
| Telemetry reads used by NVML (temperature, power, utilisation, clocks, ECC status, encoder/decoder session lists) | SYNTH from host telemetry, rate-limited (§16.4); exact command list **OPEN-6** |
| Everything under `NV2080_CTRL_CMD_PERF_*` set-side, clocks, power policy, thermal set, fuses, VBIOS, PMU, ECC config, display, `NV2080_CTRL_CMD_RC_*` set/enable/disable, `NV2080_CTRL_CMD_NVD_*`, `NV2080_CTRL_CMD_EVENT_SET_GUEST_MSI`, `NV2080_CTRL_CMD_CE_SET_*`/`_UPDATE_*`, `NV0080_CTRL_CMD_FIFO_STOP_RUNLIST`/`_START_RUNLIST`/`_SET_CHANNEL_PROPERTIES`/`_IDLE_CHANNELS`, `NV0080_CTRL_CMD_GPU_SET_*`, `NV0080_CTRL_CMD_GPU_MODIFY_SW_STATE_PERSISTENCE`, `NV0080_CTRL_CMD_FB_SET_DEFAULT_VIDMEM_PHYSICALITY`, anything with `INTERNAL` in its name | DENY |

**The exact set of controls that stock R580 userspace (libcuda, libnvidia-encode, libnvcuvid, NVML) issues is not public.** This list is the starting set. It grows only by: (a) running stock userspace against *our* frontend in a test guest, logging every DENY the frontend or device returns, and (b) adding entries after a spec review of the command's public header. Step (a) observes NVIDIA userspace calling our driver, not the stock driver; whether that is within the clean-room rules was **OPEN-7**; it is now decided (see §19).

### 12.3 Per-entry record (what `allow.rs` stores)

For every class and control: number; feature bit; disposition; `params_size` per `rm_abi`; for each params field: offset, size, treatment (checked range or value set / forced value / translated handle with required class set / passed / output-zeroed / output-translated); legal parent classes (allocations); `dup_ok`; maximum host execution time class (fast ≤ 1 ms, slow ≤ 1 s, preempting ≤ preempt timeout).

## 13. Errors and faults

### 13.1 nvpv_err

| Code | Name | Typical `nv_status` |
|---|---|---|
| 0 | `NVPV_OK` | `NV_OK` |
| 1 | `NVPV_E_PROTO` | `NV_ERR_INVALID_ARGUMENT` (framing: lengths, reserved bits) |
| 2 | `NVPV_E_VERSION` | `NV_ERR_NOT_SUPPORTED` |
| 3 | `NVPV_E_STATE` | `NV_ERR_INVALID_STATE` |
| 4 | `NVPV_E_TYPE` | `NV_ERR_NOT_SUPPORTED` |
| 5 | `NVPV_E_DENIED` | `NV_ERR_NOT_SUPPORTED` (control), `NV_ERR_INVALID_CLASS` (class), `NV_ERR_INSUFFICIENT_PERMISSIONS` (flag/field) |
| 6 | `NVPV_E_QUOTA` | `NV_ERR_NO_MEMORY` (VRAM, pinned) or `NV_ERR_INSUFFICIENT_RESOURCES` (counts, window) |
| 7 | `NVPV_E_HANDLE` | `NV_ERR_INVALID_OBJECT_HANDLE`, `NV_ERR_INVALID_OBJECT_PARENT`, `NV_ERR_INSERT_DUPLICATE_NAME` |
| 8 | `NVPV_E_RANGE` | `NV_ERR_INVALID_ADDRESS`, `NV_ERR_INVALID_OFFSET`, `NV_ERR_INVALID_LIMIT` |
| 9 | `NVPV_E_INVAL` | `NV_ERR_INVALID_PARAM_STRUCT`, `NV_ERR_INVALID_ARGUMENT`, `NV_ERR_INVALID_FLAGS` |
| 10 | `NVPV_E_RM` | the host RM's own status, passed through (the request was valid; the RM refused it) |
| 11 | `NVPV_E_RESET` | `NV_ERR_RESET_REQUIRED` (slice failed or resetting) |
| 12 | `NVPV_E_HOST` | `NV_ERR_GPU_IS_LOST`, `NV_ERR_GPU_IN_FULLCHIP_RESET`, `NV_ERR_TIMEOUT` (host-side trouble, not the guest's fault) |
| 13 | `NVPV_E_ABI` | `NV_ERR_NOT_SUPPORTED` |

A failed request has no effect (atomicity): no object created, no charge kept, no mapping left. If the host cannot guarantee that (a host RM failure in the middle of an undo), it puts the slice in FAILED (§13.4).

### 13.2 Channel errors (robust channel recovery)

When the host attributes an MMU fault, engine exception, pushbuffer/GPFIFO error, watchdog expiry or preemption timeout to a channel of the slice, it performs the bare-metal recovery for that channel's TSG (stop, remove from runlist, mark errored, write the channel's error notifier object if one is bound) and posts `EV_CHANNEL_ERROR`. `rc_type`:

| Value | Name |
|---|---|
| 1 | `NVPV_RC_MMU_FAULT` |
| 2 | `NVPV_RC_ENGINE_EXCEPTION` |
| 3 | `NVPV_RC_GPFIFO_ERROR` (malformed GPFIFO entry or pushbuffer) |
| 4 | `NVPV_RC_WATCHDOG` (no progress within budget, host spec §7.4) |
| 5 | `NVPV_RC_PREEMPT_TIMEOUT` (did not yield within the preemption timeout) |
| 6 | `NVPV_RC_HOST_REVOKED` (memory revoked, §10.3, or host-initiated stop) |

The errored channel stays allocated until the guest frees it; further work on it is ignored. Other channels of the slice and all other slices continue.

### 13.3 Transport violations (fatal for the slice)

A descriptor chain that the device cannot even parse is a transport violation: a descriptor address that VFIO cannot read, a chain longer than the queue size, a loop, a nested indirect table, an indirect table not a multiple of 16 bytes, a writable descriptor before a readable one, no writable descriptor, `avail.idx` advancing by more than the queue size, a queue address outside guest memory. The device sets `DEVICE_NEEDS_RESET`, records `last_fatal = NVPV_E_PROTO`, raises a configuration interrupt and stops processing both queues until reset. This is the virtio-prescribed reaction and affects only that slice.

### 13.4 Host-side slice failure

If the host cannot keep a slice consistent (undo failure, an unattributable fault inside slice-owned state, the slice's partition scrub failing), it moves that slice to FAILED with `last_fatal = NVPV_E_HOST`. If the physical GPU itself fails, every slice moves to FAILED and the host escalates to full GPU recovery (host spec §8.3). In FAILED, pending and new requests complete with `NVPV_E_RESET` while the device can still write responses.

## 14. Reset semantics

### 14.1 Driver-initiated reset (write 0 to `device_status`)

The device enters RESETTING and, before `device_status` reads 0:
1. stops consuming both queues;
2. revokes every guest CPU mapping of BAR2 and BAR4 (scratch page from then on);
3. preempts and removes every slice TSG from the runlists. The preemption timeout applies. A TSG that does not yield is recovered like a channel error (host spec §7.4). Only a failed recovery triggers GPU-wide escalation (§13.4; Review edit R-15);
4. frees every slice RM object, children first;
5. removes all GPU mappings of guest memory, invalidates TLBs, unpins all guest pages;
6. scrubs the VRAM partition (host spec §5.4);
7. returns every counter to zero, keeps the partition, BAR1 window and slot range reserved for this slice;
8. clears MSI-X vector assignments and queue state, `seq` restarts at 0.

The device SHOULD finish within 2 s for a slice with no hung work. The driver MUST wait for `device_status == 0` with a timeout of at least 30 s before giving up.

### 14.2 Host-initiated resets

`VFIO_DEVICE_RESET` (VM reset) and device close perform the same sequence. A VM reset therefore never needs a PCI bus reset of the physical GPU and never affects other slices.

### 14.3 What a reset does not do

It does not reset the physical GPU, change other slices, release the partition (only removing the mdev does), or change `mdev_uuid` / `gpu_uuid`.

## 15. Versioning

- `proto_major`: incompatible change in framing, a message layout, or semantics. A device supports a contiguous range of majors up to `proto_major_max`; v1 devices support exactly 1. Unknown major in HELLO → `NVPV_E_VERSION`.
- `proto_minor`: additive change (new message types behind new feature bits, new event types, new trailing fields in responses whose presence is signalled by `payload_len`). Both sides use `min(driver, device)` minor.
- New event types MAY appear in any minor; drivers MUST ignore unknown events.
- New request fields appear only behind a new feature bit or a new message type; existing request layouts never grow within a major.
- `rm_abi` is negotiated separately (§9.1) and changes the params layouts only.
- The allowlist is versioned with the host; growing it needs no protocol change.

## 16. Security

### 16.1 Threat model

The guest kernel is hostile. It controls every byte of the virtqueues, every message, the timing and number of notifies, its own memory map (it can ask the VMM to unmap memory at any time), and anything it writes to BAR2/BAR4. QEMU is trusted to the degree the host trusts any VFIO user (it is the process that opened the device); the host still validates everything that arrives from QEMU because it is guest-controlled data.

### 16.2 Guarantees (each has conformance tests in §17)

| ID | Guarantee |
|---|---|
| G1 | No guest access to any physical GPU register. BAR0 is purely paravirtual; BAR2 pages map only the slice's own USERD pages; BAR4 maps only the slice's own VRAM or its scratch page. |
| G2 | No guest-chosen physical address reaches the GPU. Every GPU-visible address is either inside the slice's VRAM partition (chosen by the host) or an IOVA produced by pinning guest memory through VFIO. |
| G3 | Namespace isolation: no message can name, read, map or free another slice's object or the host's. |
| G4 | Confidentiality across slices: VRAM is scrubbed before a partition is handed to a guest and after release; guest CPU mappings are revoked before backing memory is reused; host handles and host physical/IOVA addresses never appear in responses. |
| G5 | Bounded resources: every resource a guest can consume has a per-slice limit (§16.4). |
| G6 | Fault containment: a fault attributable to a slice affects only that slice's channel (§13.2) or, at worst, that slice (§13.3, §13.4). |
| G7 | No GPU-wide state changes from a guest: clocks, power, thermal policy, ECC, fuses, VBIOS, PMU, display, runlist control, profiling and debugging are denied. |
| G8 | Preemptibility: every guest TSG runs in a preemption mode that lets the host take the engine away within the preemption timeout; a TSG that does not yield is recovered (`NVPV_RC_PREEMPT_TIMEOUT`). |

Not guaranteed (residual risk, stated plainly): slices share L2 cache, memory bandwidth, engines, power and thermal headroom. Timing side channels and performance interference between slices exist, as between processes on one GPU and as with today's time-sliced vGPU. Guests can read host GPU temperature and power (rate-limited). Profiling counters are denied to reduce (not remove) side channels.

### 16.3 Validation checklist (the host MUST do all of these for every message)

1. Copy the readable part of the chain into a host buffer exactly once; parse only the copy (no double fetch).
2. Check chain structure (§13.3) before reading payload.
3. Check `16 + payload_len == readable length`, `≤ max_req_bytes`, writable ≥ 24.
4. Check `type` known and negotiated; state allows it.
5. Check reserved fields and flags are 0.
6. Check every length and count against its cap before multiplying; all arithmetic overflow-checked (`checked_add`/`checked_mul`).
7. Resolve every handle in the slice namespace; check its class against the allowed set for that field.
8. Apply the allowlist record field by field (§12.3); reject unlisted non-zero fields.
9. Check address ranges: alignment, non-wrap, inside the object, inside the VA object, outside host-reserved VA ranges.
10. Charge quotas before acting; undo on failure.
11. Never pass a guest-controlled length to a host copy without the cap from step 3/6.
12. Write at most `min(writable length, max_resp_bytes)` bytes of response; never write outside the writable descriptors.
13. Translate or zero every output field that could carry a host handle, kernel pointer, host physical address or IOVA.
14. Log denials with rate limiting (one line per slice per second, then counters).

### 16.4 Limits (per slice; values per profile in the host spec)

Clients, objects, VA spaces, channels (≤ `submit_slots`), TSGs, events, `MEM_DESCRIBE` entries per request, total pinned bytes, VRAM (partition), BAR1 window bytes, in-flight requests (queue size), event FIFO (1024), host CPU time: the host drains at most 64 requests per worker pass before yielding, telemetry answers cached for 100 ms. Notify storms coalesce (a notify while the worker is queued or running is a no-op). Counters of denials, protocol errors and malformed BAR accesses are exported (host spec §4.3).

## 17. Conformance tests

Every test has an ID, runs in the QEMU harness against both the fake backend and (where marked HW) the real GPU, and passes or fails without human judgement. "Device" tests drive the host with a test driver that can produce arbitrary (including malformed) traffic; "driver" tests drive the frontend against a scripted device.

Discovery and configuration
- C-PCI-1: device enumerates as `1AF4:107F` (interim) rev 1, class `030200`, in q35 `pcie=0`, q35 `pcie=1` and i440fx guests (OPEN-3).
- C-PCI-2: capability chain exactly as §3.3; each virtio cap points at the documented BAR/offset/length.
- C-PCI-3: BAR sizes as §3.1; BAR0 reserved ranges read 0; unaligned BAR0 access reads all-ones and increments the counter.
- C-PCI-4: `VIRTIO_PCI_CAP_PCI_CFG` window reads and writes reach BAR0 structures.
- C-CFG-1: `magic`, `proto_*_max`, sizes match the profile; `config_generation` increments on state change with a config interrupt.
- C-CFG-2: driver with wrong magic sets FAILED and does not bind.

Negotiation and lifecycle
- C-FEAT-1: device offers exactly the bits of §4; rejects `FEATURES_OK` without `VERSION_1` or `ACCESS_PLATFORM`.
- C-FEAT-2: messages behind a non-negotiated feature return `NVPV_E_TYPE`.
- C-LIFE-1: every transition of §7.2, including reset from each state.
- C-LIFE-2: requests before HELLO → `NVPV_E_STATE`; PING allowed.
- C-HELLO-1: vector of §9.1 accepted; caps fields consistent with config.
- C-HELLO-2: major 2 → `NVPV_E_VERSION`; unknown ABI → `NVPV_E_ABI`; page size 65536 → `NVPV_E_INVAL`; second HELLO → `NVPV_E_STATE`.
- C-UUID-1: `gpu_uuid` matches §9.3 vector; stable across device reset and host reboot.

Framing
- C-FRM-1: `payload_len` too small/large by 1 → `NVPV_E_PROTO`, no side effects.
- C-FRM-2: response area exactly 24 bytes on a message with payload → error response fits; used len correct.
- C-FRM-3: request spread over 1-byte descriptors and over an indirect table parses identically.
- C-FRM-4: used order equals avail order under 256 pipelined dependent requests.
- C-FRM-5: each transport violation of §13.3 → `DEVICE_NEEDS_RESET`, `last_fatal = 1`, config interrupt; other slices unaffected.
- C-FRM-6: EVENT_IDX on and off: no lost completions, notify suppression honoured.

RM objects and namespace
- C-RM-1: client → device → subdevice → VA space → TSG → channel → compute object → free in reverse; counters return to zero.
- C-RM-2: free client frees the tree; all charges returned.
- C-RM-3: every denied class of §12.1 → `NVPV_E_DENIED`; every class not in the allowlist (sweep all 16-bit values the host knows) → denied.
- C-RM-4: every DENY control → denied; sweep of unknown command numbers → denied.
- C-RM-5: params size off by ±1 for each allowlisted entry → `NVPV_E_INVAL`.
- C-RM-6: each "must be 0" channel param non-zero → rejected (one test per field of §10.6).
- C-RM-7: handle of another slice (same numeric value) → `NVPV_E_HANDLE`; duplicate handle → `NVPV_E_HANDLE`.
- C-RM-8: SYNTH answers: class list = exposed, FB size = quota, engines = exposed, GID = slice UUID.
- C-RM-9: atomicity: inject host RM failure at each step of RM_ALLOC; no residue.

Memory
- C-MEM-1: allocate VRAM up to quota succeeds; one more byte fails with `NVPV_E_QUOTA`; implicit allocations are charged (allocate N channels, measure).
- C-MEM-2: denied VRAM flags/attrs each rejected.
- C-MEM-3: MEM_DESCRIBE: unaligned, zero length, wrapping, overlapping, beyond guest RAM, over `max_sg_entries`, over pinned budget → each rejected with no pages left pinned.
- C-MEM-4: guest memory hot-unplug / VMM unmap of a described range → `EV_MEM_REVOKED`; GPU mappings gone; a channel touching it gets `NVPV_RC_HOST_REVOKED` or `NVPV_RC_MMU_FAULT`.
- C-MEM-5: MAP_GPU_VA of foreign memory, outside VA object, into host-reserved range, compressed kind → rejected.
- C-MEM-6: MAP_CPU window: map/unmap/remap 10,000 times; window full → `NVPV_E_QUOTA`; after unmap the guest reads the scratch page, never the old VRAM.
- C-MEM-7: after slice reset, a new tenant reading its whole partition through BAR4 sees only zeroes (scrub).
- C-MEM-8 (HW): two slices write distinct patterns to their whole windows concurrently; each reads back only its own.

Submission and events
- C-SUB-1: channel slot pages: a slot page maps exactly one channel's USERD at offset 0; writing `GPPut` executes a GPFIFO entry (fake backend: semaphore release; HW: copy-engine copy).
- C-SUB-2: BAR2 page of a freed channel reads the scratch page.
- C-EV-1: EVENT_ALLOC + arm + trigger → `EV_NOTIFY` with the cookie.
- C-EV-2: eventq starved → FIFO holds 1024; then `EV_OVERFLOW` with the exact dropped count, delivered first.
- C-EV-3: `seq` increments by one per event and restarts at 0 after reset.
- C-EV-4: channel MMU fault → `EV_CHANNEL_ERROR{rc_type=1, fault_va}`; the other channels of the slice keep running.
- C-EV-5 (HW, stock userspace): spurious wake on every event object after overflow does not break CUDA, NVENC or NVDEC test programs.

Reset
- C-RST-1: driver reset with 64 live channels, mapped windows and pinned memory completes; counters zero; partition scrubbed; < 2 s with no hung work.
- C-RST-2: `VFIO_DEVICE_RESET` and close perform the same.
- C-RST-3: reset of slice A while B and C run CUDA and NVENC: B and C throughput within 10% and no errors.
- C-RST-4: reset during each in-flight message type completes the message with `NVPV_E_RESET` or completes it normally, never both, never neither.

Security and robustness
- C-SEC-1: structure-aware fuzzer: 24 h, random valid-looking messages per type, no host panic, no KASAN/UBSAN/lockdep report, no leak (kmemleak), counters consistent.
- C-SEC-2: raw ring fuzzer: random descriptor tables, indices and notifies; every outcome is either an error response or NEEDS_RESET.
- C-SEC-3: notify storm (10⁶ notifies/s from the guest) costs the host ≤ one worker pass per drain; other slices' latency p99 within 2× baseline.
- C-SEC-4: race MEM_DESCRIBE / MAP_GPU_VA / VMM unmap / reset in a tight loop (10⁵ iterations): no use-after-free (KASAN), no pinned-page leak.
- C-SEC-5: every output params field marked output-zeroed/translated is checked: no host handle, kernel pointer or host address in any response (scan responses for values in host address ranges and host handle sets).
- C-SEC-6: G7: a guest sweeping every control number on every exposed class changes no host-observable GPU-wide state (clocks, power limit, ECC mode, runlist state) — compared before/after on HW.
- C-SEC-7 (HW): a non-terminating compute kernel in slice A: B's work continues; A's channel gets `NVPV_RC_WATCHDOG` or `NVPV_RC_PREEMPT_TIMEOUT` within budget.

Interop
- C-INT-1: Linux guest virtio core binds the frontend by virtio ID; `virtio_pci_modern` finds shm region 1 via `get_shm_region`.
- C-INT-2: guest with vIOMMU (`intel-iommu` in QEMU) works because all addresses go through the DMA API (`ACCESS_PLATFORM`).

## 18. Implementation notes (non-normative)

- Host request processing runs in a per-slice work item (it sleeps: `vfio_dma_rw`, page pinning, RM calls). The notify trap only queues the work item.
- Event production happens in interrupt context: the ISR path pushes into the per-slice FIFO (lock-free single-producer or spinlock) and queues the work item that writes the eventq.
- Keep params structs out of the kernel stack (nvdriver's ≤ 1 KiB stack rule): one preallocated request/response buffer pair per slice.

## 19. OPEN items

| ID | Item | Who resolves |
|---|---|---|
| OPEN-1 | Interim virtio ID 63 over PCI vs early allocation; actual ID after the request | virtio TC via the request |
| OPEN-2 | How the TC prefers the submit aperture to be described (device config vs vendor capability `cfg_type 9`) | virtio TC |
| OPEN-3 | Whether the PCIe capability helps or hurts on q35/i440fx | QEMU harness test C-PCI-1 |
| OPEN-4 | Whether Pascal needs any host action after a `GPPut` write for the GPU to fetch new GPFIFO entries (decides `NVPV_F_SUBMIT_KICK`) | nvdriver's bare-metal submission path (from a clean reading of its behaviour or public docs: open-gpu-doc, envytools, nouveau). Never from the stock driver |
| OPEN-5 | Per-slice accounting for compression tags and ZCULL so that compressed kinds can be allowed | host spec follow-up; performance impact measured in milestone M8 (README) |
| OPEN-6 | The exact telemetry and NVML-facing controls stock userspace issues, and their SYNTH answers | process of §12.2 |
| OPEN-7 | **CLOSED 2026-12-06 (project decision):** logging which RM requests stock NVIDIA userspace sends to **our** frontend is allowed as interop observation to grow the allowlist. Tracing or disassembling NVIDIA's driver stays forbidden | — |
| OPEN-11 | Pushbuffer-level isolation is enforced by hardware: CE physical mode, `PRIV_KERNEL` GPFIFO entries, `MEM_OP` methods and host-owned buffers mapped into slice VA spaces (Review edit R-16) | Silicon in our lab (C-SEC-8..11). This gates any guest on silicon |
| OPEN-8 | `rm_abi` release to pin (the R580 headers nvdriver builds against) | M1 baseline (README) |
| OPEN-9 | Whether stock R580 `nvidia-uvm` accepts a GPU that reports no replayable faults and no access counters while being Pascal | M7 acceptance test; guest frontend spec |
| OPEN-10 | Slice-filtered utilisation (GPU/encoder/decoder busy per slice) has no public per-TSG busy counter we know of; v1 may report "not available" | host spec follow-up; measured approach must use only nvdriver-visible state |

## 20. Sources (all public)

- OASIS virtio specification, git `oasis-tcs/virtio-spec` master: `content.tex` (device status, feature bits, device reset, device types table), `newdevice.tex` (device-number allocation, experimental IDs, MSI-X guidance), `transport-pci.tex` (PCI discovery, capabilities), `shared-mem.tex` (shared memory regions).
- Linux (torvalds/linux master): `include/uapi/linux/virtio_pci.h`, `virtio_config.h`, `virtio_ids.h`, `virtio_ring.h`; `drivers/virtio/virtio_pci_modern_dev.c`, `virtio_pci_modern.c`; `include/uapi/linux/vfio.h`.
- QEMU master: `hw/vfio/pci.c` (vendor-specific capability pass-through, MSI-X emulation).
- NVIDIA `open-gpu-kernel-modules` main (MIT): `src/common/sdk/nvidia/inc/class/cl0000.h cl0002.h cl003e.h cl0040.h cl0070.h cl0071.h cl0080.h cl2080.h cl50a0.h cl503c.h cl83de.h cl9010.h cl9067.h cl90cc.h cl90f1.h cla06c.h cla080.h clb0b0.h clb0cc.h clb6b0.h clc06f.h clc097.h clc0b5.h clc0b7.h clc0c0.h clc197.h clc1b0.h clc1b5.h clc1b7.h clc1c0.h clc2b0.h clc2b7.h`, `alloc/alloc_channel.h`, `nvos.h`, `nvstatuscodes.h`, `ctrl/ctrla06c.h`, `ctrl/ctrla06f/*.h`, `ctrl/ctrl0080/ctrl0080{gpu,fifo,fb,host}.h`, `ctrl/ctrl2080/ctrl2080{gpu,fb,ce,mc,bus,perf,event,rc,gr,thermal}.h`, `ctrl/ctrl906f.h`, `ctrl/ctrl90f1.h`.
- nvdriver (public interfaces only, see README): `kernel-open/nvidia/pci_driver.c` (driver name, module parameter style, error handlers), `docs/GPU_NICE.md` and `src/nvidia/src/gpu_nice.rs` public constants (TSG timeslice/interleave/preempt levers).
- Our design overview: [`README.md`](README.md).

---

## Review edits (third-party clean-room review, 2026-12-06)

Every edit below is **normative**. Where it conflicts with earlier text, the edit wins. Each edit cites the public source it rests on. Linux paths are from torvalds/linux master, NVIDIA paths from NVIDIA/open-gpu-kernel-modules main, virtio paths from oasis-tcs/virtio-spec master, all as of 2026-12-06. Line numbers refer to those revisions.

### R-1 (§2.2) Subsystem device ID
Subsystem device ID = `0x0040`, not `NVPV_VIRTIO_ID` (63 = 0x3F). Source: virtio-spec `transport-pci.tex:66` ("Non-transitional devices SHOULD have a PCI Subsystem Device ID of 0x40 or higher"). Edited in place.

### R-2 (§2.3) Device ID request status
Decided on 2026-12-06: send the OASIS request once this spec passes review, and use provisional ID 63 with the `NVPV` magic guard until an ID is allocated. OPEN-1 is now only "the TC's answer". Verified facts:
- The spec's Device Types table ends at 50, and 37 is missing from it (virtio-spec `content.tex:758-806`).
- Linux uses 37 (`VIRTIO_ID_DMABUF`, `include/uapi/linux/virtio_ids.h`).
- Modern PCI IDs are `0x1040 + id`, up to `0x107F` (`transport-pci.tex:22-24, 64`).
- Experimental drivers use "65535 and work backwards" (`newdevice.tex:35`).
- The request address is `virtio-comment@lists.linux.dev`, after subscribing (`newdevice.tex:31-33`).

Add this sentence to the request text: "The device also exposes a non-virtio MMIO BAR for per-channel GPU work-submission pages, described in device configuration."

### R-3 (§4.1) Transport feature bits
The device offers exactly `VERSION_1`, `ACCESS_PLATFORM`, `INDIRECT_DESC` and `EVENT_IDX`. It MUST NOT offer any other bit in the transport ranges. That includes 24, 27, 34-40, `VIRTIO_F_ADMIN_VQ` (41) and `VIRTIO_F_SUSPEND` (43). It also includes every bit a later spec revision defines. Source: `content.tex:103-108` (bit ranges) and `content.tex:853-945` (bit list, incl. `SUSPEND(43)`).

### R-4 (§5, §7.1) When the driver checks the magic
The Linux virtio core sets `DRIVER` and then negotiates features before `drv->probe` runs (Linux `drivers/virtio/virtio.c:282, 345-349`). It calls `drv->validate` in between. The frontend checks `magic` and `proto_major_max` in `validate`. A mismatch returns an error, and the core then sets `FAILED` (`virtio.c:365`). Reading config before `FEATURES_OK` is allowed: "driver MAY read (but MUST NOT write) the device-specific configuration fields … before accepting it" (`content.tex:533`). Edited in place in §5 and §7.1.

### R-5 (§8.4, §9-§12) Missing message layouts
- `PING`, `RM_FREE`, `RM_DUP_OBJECT`, `UNMAP_GPU_VA`, `UNMAP_CPU`, `EVENT_ALLOC` and `CHANNEL_KICK`: the success response payload is empty (`payload_len = 0`).
- `CHANNEL_KICK` request: `struct nvpv_channel_kick_req { le32 h_client; le32 h_channel; };` (8 bytes).
- `QUERY_TELEMETRY` (`0x0400`) has no layout in v1. A v1 device MUST NOT offer `NVPV_F_TELEMETRY`. NVML telemetry goes through SYNTH `RM_CONTROL` entries (OPEN-6). The bit and type number stay reserved for a later minor.

### R-6 (§10, §12.3) Pointer-bearing allocation params
`NV_MEMORY_ALLOCATION_PARAMS` (class `0x40`) carries `NvP64 address` [OUT] (`src/common/sdk/nvidia/inc/nvos.h:1622-1659`). The §10 rule "pointer structs are never forwarded as-is" therefore applies, with these per-field treatments:
- `address`: MUST be 0 on input; output-zeroed.
- `offset` [IN/OUT]: MUST be 0 on input, because fixed-address allocation is denied. On output it is translated to a **partition-relative** offset and never the host FB offset (G4).
- `owner`: forced to the slice tag.
- `type`: checked against an allowlisted `NVOS32_TYPE_*` set.
- `internalflags`, `ctagOffset`, `hVASpace`: MUST be 0.
- `rangeLo`/`rangeHi`: forced to the partition.
- `numaNode`: forced to -1.
- `comprCovg`, `zcullCovg`: MUST be 0 on input (compression and ZCULL are denied in v1).
- `tag`: passed.

### R-7 (§10.4) VRAM allocation flags: allowlist
Permitted `NVOS32_ALLOC_FLAGS_*` (names from `nvos.h`):
- `IGNORE_BANK_PLACEMENT`, `FORCE_MEM_GROWS_UP`, `FORCE_MEM_GROWS_DOWN`, `FORCE_ALIGN_HOST_PAGE`;
- `ALIGNMENT_HINT`, `ALIGNMENT_FORCE`;
- `NO_SCANOUT`, `PITCH_FORCE`, `MAP_NOT_REQUIRED`, `SKIP_ALIGN_PAD`;
- `USER_READ_ONLY`, `DEVICE_READ_ONLY`.

`USE_BEGIN_END` is set **by the host**, together with the forced range. Every other flag is denied with `NVPV_E_DENIED`. That includes `MEMORY_HANDLE_PROVIDED`, `VIRTUAL`, `SPARSE`, `LAZY`, `KERNEL_MAPPING_MAP`, `PREFER_PTES_IN_SYSMEMORY`, `FORCE_DEDICATED_PDE`, `FORCE_INTERNAL_INDEX`, `MAXIMIZE_ADDRESS_SPACE`, `BANK_*` and `ZCULL_*`, plus the flags listed in §10.4. The set grows only through the §12.2 process: interop logging at our frontend (decided as allowed, OPEN-7), followed by a header review.

### R-8 (§10.6) Channel, TSG and device allocation params
- **`NV_CHANNEL_ALLOC_PARAMS`** (`alloc_channel.h:296-347`):
  - `hHandleVASpace`: translated; its class must be `FERMI_VASPACE_A`.
  - `hVASpace` (also an `NvHandle` in the header): translated under the same rule.
  - If both `hHandleVASpace` and `hVASpace` are non-zero → `NVPV_E_INVAL`.
  - `cid`: MUST be 0 on input; the host RM owns it.
  - `NVOS04_FLAGS_PRIVILEGED_CHANNEL` MUST be FALSE. The header says this flag grants "admin privilege … so that guest can update page tables in physical mode and do scrubbing" (`alloc_channel.h:135-143`).
- **`NV_CHANNEL_GROUP_ALLOCATION_PARAMETERS`** is defined in `nvos.h` (around line 2913-2923), not `cla06c.h`:
  - `bIsCallingContextVgpuPlugin`: forced 0;
  - `reserved`, `reserved2`, `internalFlags`: MUST be 0;
  - `hObjectError`, `hObjectEccError`, `hVASpace`: translated;
  - `engineType`: must be exposed.
- **`NV0080_ALLOC_PARAMETERS`** (`class/cl0080.h:54-64`):
  - `hTargetClient` and `hTargetDevice` MUST be 0. They name another client's device.
  - `hClientShare`: translated (a client of this slice) or 0.
  - `vaSpaceSize`, `vaStartInternal`, `vaLimitInternal`, `vaMode`: checked against host limits.
  - `flags`: checked.
- **`NV_VASPACE_ALLOCATION_PARAMETERS`** is defined in `nvos.h` (around line 3160-3172). These treatments implement §10.7's filter:
  - `pasid`: MUST be 0.
  - `index`: checked.
  - `bigPageSize`: from a value set.
  - Permitted flags: `NONE`, `MINIMIZE_PTETABLE_SIZE`, `OPTIMIZE_PTETABLE_MEMPOOL_USAGE`, `VA_INTERNAL_LIMIT` (range checked), `REQUIRE_FIXED_OFFSET`, `ALLOW_ZERO_ADDRESS`.
  - Denied flags: `RETRY_PTE_ALLOC_IN_SYS` (page tables outside the partition), `SHARED_MANAGEMENT`, `IS_EXTERNALLY_OWNED`, `ENABLE_NVLINK_ATS`, `ENABLE_NVLINK_ATS_TEST`, `ENABLE_PAGE_FAULTING` (§9.1, no replayable faults), `SKIP_SCRUB_MEMPOOL`, `PTETABLE_HEAP_MANAGED`.

### R-9 (§10.7) MAP_GPU_VA flags: allowlist
Permitted `NVOS46_FLAGS_*` fields (`nvos.h`):
- `ACCESS`, `32BIT_POINTER`;
- `PAGE_KIND` (non-compressed kinds only);
- `CACHE_SNOOP`, `SHADER_ACCESS`, `PAGE_SIZE`;
- `DMA_OFFSET_GROWS`, `DMA_OFFSET_FIXED`;
- `GPU_CACHEABLE`, `SYSTEM_L3_ALLOC`.

Denied:
- `KERNEL_MAPPING`, `PAGE_KIND_OVERRIDE`;
- `P2P`, `P2P_ENABLE`, `P2P_SUBDEVICE_ID`, `P2P_SUBDEV_ID_TGT`;
- `TLB_LOCK`, `DMA_UNICAST_REUSE_ALLOC`;
- `ENABLE_FORCE_COMPRESSED_MAP`, `DISABLE_ENCRYPTION`;
- **`DEFER_TLB_INVALIDATION`**. A deferred invalidate would leave the guest stale translations to memory that is then freed and reused.

The host completes the TLB invalidate before `UNMAP_GPU_VA` (and every revocation) returns.

### R-10 (§10.3) Revocation must stop the GPU before unpinning
VFIO requires the driver to unpin inside `dma_unmap`. Type1 calls it for the whole `vfio_dma` range and retries. It hits `BUG_ON` (a host crash) if pins remain after 10 retries (Linux `drivers/vfio/vfio_iommu_type1.c:1371-1391, 1524-1533`). Required order for every revocation:
1. Remove the GPU mappings of the object.
2. Invalidate the TLBs.
3. Preempt every slice TSG bound to a VA space that mapped the object, and wait.
4. Unpin.

If a preempt does not complete within the timeout, the host stops the physical GPU from mastering the bus, then unpins, then escalates GPU-wide (§13.4). Stopping bus mastering means clearing PCI Command Bus Master on the GPU. Every slice goes to FAILED. The host never unpins a page that a running engine may still reach, and never leaves a page pinned when `dma_unmap` returns.

### R-11 (§10.5) Scratch page
Each slice has its own scratch page, never shared. The host zero-fills it at create and at every reset (§14.1). Without this, data a tenant wrote to the scratch page leaks to the next tenant of the same mdev.

### R-12 (§12.2) BUS info
`NV2080_CTRL_CMD_BUS_GET_INFO_V2` moves from "FORWARD, filtered" to **SYNTH**, with a per-index allowlist table like `GPU_GET_INFO_V2`. Indices not in the table return 0. This follows the allowlist principle of §16.

### R-13 (§16.4) Host CPU and interrupt fairness
- Each slice's request processing runs on its own ordered workqueue (or an equivalent per-slice serial context). A pass yields after 64 requests **or** 10 ms of host time, whichever comes first.
- `EV_NOTIFY` coalesces per event object: at most one undelivered `EV_NOTIFY` per `h_event` sits in the FIFO. A repeat sets a pending bit and is not queued twice. This bounds the FIFO and host work under guest-driven interrupt storms. The C-EV-2 overflow semantics still apply to distinct events.
- Test C-SEC-12: a guest that triggers non-stall interrupts as fast as it can raises the p99 request latency of another slice by at most 2×.

### R-14 (§9.1) `rm_abi` encoding
Releases with two components encode `patch = 0`. One public example is tag `580.142` (`git ls-remote --tags https://github.com/NVIDIA/open-gpu-kernel-modules`, 2026-12-06). Leading zeros are dropped (`04` → 4). The frontend's `rm_abi` MUST equal the release of the stock userspace installed in the guest, because NVIDIA userspace and kernel interface versions must match. OPEN-8 proposal: pin `580.178.04`. It is a public tag and the release nvdriver's current userspace pairing uses. M1 confirms it.

### R-15 (§14.1 step 3) Non-yielding TSG
A non-yielding TSG gets per-TSG recovery first (`NVPV_RC_PREEMPT_TIMEOUT`). The host escalates GPU-wide only when recovery fails. This matches host spec §7.4. Edited in place.

### R-16 (§16) Pushbuffer-level isolation (new §16.5) and OPEN-11
G1/G2 cover registers, PTEs and BARs. They do not cover what a guest's **own pushbuffer** can ask the engines to do. Public headers show that such commands exist:
- **CE physical addressing.** `NVC0B5_SET_SRC_PHYS_MODE` / `SET_DST_PHYS_MODE` with targets `LOCAL_FB`, `COHERENT_SYSMEM` and `NONCOHERENT_SYSMEM`, and `NVC0B5_LAUNCH_DMA_{SRC,DST}_TYPE_PHYSICAL` (`class/clc0b5.h:56-102`).
- **Kernel-privilege GPFIFO entries.** `NVC06F_GP_ENTRY1_PRIV_KERNEL` (`class/clc06f.h:215-217`). The guest writes its own GPFIFO entries.
- **Host-class MMU operations.** `NVC06F_MEM_OP_*`, including TLB invalidates that name a PDB by aperture and physical address (`clc06f.h:132-164`).
- **Privileged PTEs.** The MMU format has a PTE privilege bit (`open-gpu-doc` @9fdf5c4 `manuals/volta/gv100/dev_mmu.ref.txt:350-352` `NV_MMU_VER2_PTE_PRIVILEGE`; Pascal format `pascal/gp100-mmu-format.pdf`).

Normative:
1. The host creates every slice channel as a user (non-privileged) channel (R-8). It never sets any privileged attribute on slice channels, TSGs or contexts.
2. Any host-owned memory mapped into a slice VA space (for example engine-global context buffers) MUST either come from the slice partition or be mapped with the PTE privilege bit set. The host MUST NOT map another slice's memory or host data into a slice VA space as a user-accessible mapping.
3. Before any guest runs on silicon, these hardware negative tests MUST pass on the lab GPU:
   - **C-SEC-8:** a CE `LAUNCH_DMA` with a physical source or destination (FB and sysmem) from a slice channel does not complete the access. It raises an attributable channel error.
   - **C-SEC-9:** a GPFIFO entry with `PRIV_KERNEL` from a slice channel is not executed with kernel privilege. It raises an attributable channel error.
   - **C-SEC-10:** `MEM_OP` TLB invalidates aimed at another slice's or the host's PDB cause no cross-slice data access. The test measures the performance effect and records it.
   - **C-SEC-11:** a compute kernel that reads and writes every VA the host mapped privileged into its VA space faults and is attributed.
4. If C-SEC-8 fails, the copy-engine classes leave the allowlist and the host must provide copies some other way. That needs a spec change. If C-SEC-9 or C-SEC-11 fails, the design is blocked: model C relies on hardware user/kernel separation. The design records these results as the basis for G1/G2.

Every C-SEC-8..11 failure is a security finding, not a test flake. Nobody may resolve OPEN-11 by observing the stock driver.

### R-17 (§17) Additional conformance tests
- **C-RM-10:** each of the following → `NVPV_E_DENIED` or `NVPV_E_INVAL`: `NVOS04_FLAGS_PRIVILEGED_CHANNEL`; `bIsCallingContextVgpuPlugin`; non-zero `hTargetClient`/`hTargetDevice`; both channel VA handles set; every denied VA-space flag.
- **C-MEM-9:** each denied `NVOS46` flag (incl. `DEFER_TLB_INVALIDATION`) and each denied `NVOS32` flag is rejected. One test per flag.
- **C-MEM-10:** a tenant writes the scratch page. After reset, and in a new mdev, the next tenant reads zeroes.
- **C-MEM-11:** VMM unmap of a described range while a channel copies from it: no host splat, no type1 `BUG_ON`, pins 0 afterwards. If the preempt is forced to time out (fake backend hook), the path is bus-master-off then escalate, never unpin-while-running.
- **C-SEC-8..12:** as above (R-13, R-16).

### R-18 (§19) OPEN items: updated classification
| ID | Class | Note |
|---|---|---|
| OPEN-1 | Upstream (virtio TC) | Interim ID 63 + magic decided. Send the request now (R-2) |
| OPEN-2 | Upstream (virtio TC) | Not blocking: the aperture is described in device config. `shared-mem.tex:39-41` forbids "control" and "stream data" regions, which supports keeping BAR2 out of shm |
| OPEN-3 | QEMU harness | QEMU source settles the expected outcome: on an express root bus the cap becomes an RC-integrated endpoint with link fields cleared; behind a conventional bus on q35 it is hidden; on i440fx it is shown as is (QEMU `hw/vfio/pci.c:2217-2290`). Vendor caps pass through (`pci.c:2380-2398, 2472`). C-PCI-1 confirms |
| OPEN-4 | Silicon (lab GPU) | Public hint: the usermode doorbell (`NVC361_NOTIFY_CHANNEL_PENDING`) belongs to `VOLTA_USERMODE_A` (`class/clc361.h`), so Pascal has no such class. Confirm with C-SUB-1 (HW): a `GPPut` write alone starts the copy |
| OPEN-5 | Deferred (v2) + silicon measurement | v1 is closed by denying compression and ZCULL |
| OPEN-6 | Process decided (interop logging); work: QEMU harness then silicon | Run stock NVML/`nvidia-smi` against the fake backend in L2 first, then on the lab GPU |
| OPEN-7 | **Closed 2026-12-06** (decision) | |
| OPEN-8 | Decision at M1 (proposal `580.178.04`, R-14) | No hardware needed |
| OPEN-9 | QEMU harness first (L2: stock 580 `nvidia-uvm` loads against the frontend's caps), then silicon | |
| OPEN-10 | Follow-up spec + silicon | v1 reports "not available" |
| OPEN-11 | Silicon (lab GPU), **gating** | R-16 |

### R-19 (§20) Sources added by review
- `nvos.h`: event class numbers `0x78`/`0x79`/`0x7E` (lines 394-399), `NV_MEMORY_ALLOCATION_PARAMS`, `NV_CHANNEL_GROUP_ALLOCATION_PARAMETERS`, `NV_VASPACE_ALLOCATION_PARAMETERS`, `NVOS32_*`, `NVOS46_*`, `NV_VASPACE_ALLOCATION_FLAGS_*`.
- `alloc_channel.h:135-143, 296-347`.
- `cl0080.h:54-64`.
- `clc0b5.h:56-102`.
- `clc06f.h:48-64` (USERD control is 512 bytes), `132-164`, `215-217`.
- `class/clc361.h` (open-gpu-kernel-modules main).
- Linux master `drivers/virtio/virtio.c` and `drivers/vfio/vfio_iommu_type1.c`.
- open-gpu-doc @9fdf5c4: `manuals/volta/gv100/dev_mmu.ref.txt`, `pascal/gp100-mmu-format.pdf` (cited, not parsed).

### Reviewer's verification of existing content (no change needed)
- HELLO test vector (§9.1): all 68 bytes, the length (52) and `rm_abi` `0x2441A408` recomputed.
- UUID v5 vector (§9.3) recomputed: `bbda6675-e1d0-5203-8959-2403e4ac67db`.
- Struct offsets and natural alignment checked for every struct in §5, §8, §9-§11.
- The capability-chain offsets in §3.3 fit 256 bytes. `virtio_pci_cfg_cap` is 20 bytes, so it ends at `0xC0`.
- The common config is `0x40` bytes (`virtio_pci.h:188-196`).
- Every class number and control name in §10-§12 was found in the cited public headers.
- No closed-binary labels or offsets appear anywhere in the spec.

## Review edits (third-party clean-room review of the guest frontend, 2026-12-07)

These edits close the cross-spec findings of the guest frontend spec ([`guest-frontend.md`](guest-frontend.md) §21.1, resolved in its FE-R3). They are **normative**, and they are deliberately small. Each one either restricts v1 or states a rule the earlier text left implicit. None changes a wire layout. Paths under `inc/` are relative to `src/common/sdk/nvidia/inc/` in open-gpu-kernel-modules tag 580.178.04 (MIT).

### R-20 (§4.2, §10.6, OPEN-4) `NVPV_F_SUBMIT_KICK` is not offered in v1
- A v1 device MUST NOT offer `NVPV_F_SUBMIT_KICK`. Bit 5 and message type `0x0500 CHANNEL_KICK` stay reserved for a later minor, as R-5 did for `NVPV_F_TELEMETRY`. A v1 driver that sees the bit offered refuses to bind.
- Reason: stock userspace writes `GPPut` straight into the slot page (`Nvc06fControl`, `inc/class/clc06f.h:48-64`) and has no way to send a message. A host that needs a kick could never serve stock userspace.
- If C-SUB-1 on silicon shows that a `GPPut` write alone does not start work, OPEN-4 **blocks the design** and needs a spec change for host and frontend. It is not a host option.
- Host implementers do not implement `CHANNEL_KICK`. The codec rejects type `0x0500` with `NVPV_E_TYPE`, which §8.4 already requires for a type whose feature was not negotiated.

### R-21 (§10.7) What `MAP_GPU_VA` / `UNMAP_GPU_VA` do not carry in v1
- `MAP_GPU_VA` has no `flags2` and no kind override. Its meaning equals `NVOS46_PARAMETERS` with `flags2 = 0` (`NVOS46_FLAGS2_GPU_CACHE_SNOOP_DEFAULT`, `inc/nvos.h:2161-2164`) and `NVOS46_FLAGS_PAGE_KIND_OVERRIDE_NO` (`nvos.h:2113-2115`; the override flag is already denied by R-9, and `kindOverride` applies only with it, `nvos.h:2177`).
- `UNMAP_GPU_VA` always removes the **whole** mapping that `MAP_GPU_VA` created at `(h_client, h_dma, dma_offset)`. There is no partial unmap in v1. (`NVOS47_PARAMETERS.size`, `nvos.h:2203`, has no counterpart.)
- `h_memory` MUST name the memory of that mapping, else `NVPV_E_HANDLE`. No mapping at `dma_offset` → `NVPV_E_RANGE`.
- `nvpv_unmap_gpu_va_req.flags` MUST be 0, else `NVPV_E_INVAL`. `NVOS47_FLAGS_DEFER_TLB_INVALIDATION` (`nvos.h:2190`) is not carried, because the host always completes the invalidate before replying (R-9).
- Any of these can be added later only as a new message type behind a new feature bit (§15), after interop logging at our frontend shows a need.
- New test **C-MEM-12:** `UNMAP_GPU_VA` with `flags ≠ 0` → `NVPV_E_INVAL`; with the wrong `h_memory` → `NVPV_E_HANDLE`; at a `dma_offset` with no mapping → `NVPV_E_RANGE`. A valid unmap removes the whole mapping, and a GPU access to any page of it then faults.

### R-22 (§11.1, §12.2, §13.2) Channel errors have one source: `EV_CHANNEL_ERROR`
- `EV_CHANNEL_ERROR` is the only way a slice learns of a channel error. The frontend turns it into RC notifications for the guest's listeners.
- `EVENT_ALLOC` with notify index `NV2080_NOTIFIERS_RC_ERROR` (37, `inc/class/cl2080_notification.h:74`) → `NVPV_E_DENIED`. So is `NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION` for that index.
- Reason: the host RM raises subdevice RC notifications for every channel of the GPU. Forwarding them would show a slice other slices' and the host's errors (G3/G4), and it would double-deliver the slice's own.
- General rule for §11.1: the §12.3 record of each allowed `EVENT_ALLOC` parent class carries a **notify-index allowlist**. A device- or subdevice-level index may be on it only if the host delivers it to slice *s* solely for events caused by *s*'s own channels (owner tag, host spec §8.1). Every other index is denied.
- The v1 index list grows by the §12.2 process. It starts empty for subdevice and device parents. Channel-parent indices for the slice's own channels are allowed.
- New test **C-EV-6:** `EVENT_ALLOC` and `EVENT_SET_NOTIFICATION` on index 37 → denied. An MMU fault in slice A yields `EV_CHANNEL_ERROR` in A only, and no event of any type in B or C.

### R-23 (§10.3, §13.2, R-10) Error notifiers that live in guest memory
When a channel's bound error notifier (`hObjectError` / `hObjectEccError` in `NV_CHANNEL_ALLOC_PARAMS`, or one set by `NVA06F_CTRL_CMD_SET_ERROR_NOTIFIER`) is a `MEM_DESCRIBE` object:
- The host writes it only while the object is pinned and not revoked, within the object's bounds, under the slice mutex, and before it posts `EV_CHANNEL_ERROR`. It writes through the pinned page frames, or `vfio_dma_rw()` on the IOVA (`include/linux/vfio.h`). If the object is revoked, the write is skipped and the event is still posted.
- Revocation (R-10) gains a step before unpin: destroy every host kernel mapping and host RM memory descriptor of the object. After unpin, no host path can write the old pages.
- The notifier layout is `NvNotification` (`inc/nvgputypes.h`). The values are what the host RM's own recovery writes.
- New test **C-MEM-13:** bind a `MEM_DESCRIBE` object as the error notifier, revoke it by VMM unmap, then fault the channel. There is no write to the unpinned pages (KASAN, plus a guard pattern in the old pages), and `EV_CHANNEL_ERROR` is still delivered.

### R-24 (§9.1, R-8, OPEN-9) Guest UVM, and VA-space fields R-8 left out
- §9.1 `NVPV_CAP_NO_REPLAYABLE_FAULTS`: "its UVM layer" means the frontend's **own** UVM node. Decided on 2026-12-06: guests never load stock `nvidia-uvm`; managed memory stays in system memory with no migration (frontend spec §11).
- OPEN-9 now reads: "Does stock libcuda accept the frontend's own UVM node reporting a non-fault-capable Pascal GPU?" Class: harness, then silicon (frontend test FE-UVM-3). It replaces the R-18 row.
- `NV_VASPACE_ALLOCATION_PARAMETERS` (`inc/nvos.h:3125-3164`): R-8 listed `pasid`, `index`, `bigPageSize` and `flags` only, so under §10's "fields not listed are rejected if non-zero", a VA space with a chosen base or size would be refused. Added treatments:
  - `vaBase` [in/out]: checked. 0, or aligned to the VA space's largest page size, and outside every host-reserved range. Passed, and the output is returned.
  - `vaSize` [in/out]: checked. 0 (default), or ≤ the GPU VA limit. Passed, and the output is returned.
  - `vaStartInternal` / `vaLimitInternal`: non-zero only with `VA_INTERNAL_LIMIT`, range-checked (as R-8).
  - `NV_VASPACE_ALLOCATION_FLAGS_IS_MIRRORED` and `IS_FLA` are denied. They are named here only for clarity, because R-8's permitted list already excludes them.
- C-RM-10 gains: `vaBase` misaligned or inside a host-reserved range → `NVPV_E_INVAL`; `IS_MIRRORED` → `NVPV_E_DENIED`.

### Implementer impact (host side, for forwarding)
1. Never offer bit 5; no `CHANNEL_KICK` code (R-20).
2. `UNMAP_GPU_VA`: whole mapping only, `flags` 0, `h_memory` must match (R-21).
3. Deny notify index 37 in `EVENT_ALLOC` and `EVENT_SET_NOTIFICATION`; notify-index allowlist per parent class, with owner-tag filtering for device and subdevice indices (R-22).
4. Error-notifier writes stay inside the pin lifetime; drop kernel mappings and memory descriptors before unpin (R-23).
5. VA-space allowlist record: `vaBase`, `vaSize`, internal range (R-24).

### R-25 (§9.1 `max_params_size`, host spec §4.1) — **PROPOSED (implementation feedback, 2026-12-07); not yet reviewed**
- Problem: host spec §4.1 sets `max_params_size` = 4,096 for every v1 profile, but two §12.2 v1 controls have larger params blocks at `rm_abi` 580.178.04: `NV2080_CTRL_CMD_GR_GET_GLOBAL_SM_ORDER` (9,240 bytes) and `NV2080_CTRL_CMD_RC_GET_ERROR_V2` (8,200 bytes) (sizes from `sizeof` over the MIT open-gpu-kernel-modules 580.178.04 headers, computed by our ABI generator script). §10 requires `params_size ≤ max_params_size`, so both entries could never be sent.
- Proposal: `max_params_size` = **16,384** for all v1 profiles (next power of two above the largest v1 record). A full `RM_CONTROL` request is then at most 16 + 16 + 16,384 bytes and its response 24 + 8 + 16,384 bytes, well inside `max_req_bytes`/`max_resp_bytes` (65,536). No wire layout changes; the value is advertised in `nvpv_caps.max_params_size` as before.
- Rule to keep it consistent: every allowlist record's `params_size` MUST be ≤ `max_params_size` for the `rm_abi` it applies to (checked by a unit test in `allow.rs`). Growing the allowlist past this limit needs a spec change, not a silent truncation.
- Implemented in our host branch (`vgpu_host::profile::limits::MAX_PARAMS_SIZE`), pending review.
