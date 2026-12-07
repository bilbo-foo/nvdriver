//! Public RM values the `HostRm` contract names.
//!
//! Every value is from NVIDIA's MIT open-gpu-kernel-modules 580.178.04 SDK headers
//! (`src/common/sdk/nvidia/inc/`), read as public interface definitions: class IDs from
//! `class/*.h` and `nvos.h`, control command IDs from `ctrl/*.h`, flag fields from `nvos.h`
//! and `alloc/alloc_channel.h`. Structure sizes and field offsets were taken with
//! `sizeof`/`offsetof` on those headers (LP64; the structures have the same layout on
//! x86_64 and aarch64). The two exceptions are marked: the timeslice bounds and the
//! refused lists are contract choices of the RFC, not header values.
//!
//! An implementation enforces the refused lists; the conformance suite and the fake use
//! the rest. Nothing here has state or generates code beyond two lookups and two field
//! helpers.

// ------------------------------------------------------------------ classes

/// `NV01_ROOT` (class/cl0000.h): a client.
pub const NV01_ROOT: u32 = 0x0;
/// `NV01_EVENT` (class/cl0005.h).
pub const NV01_EVENT: u32 = 0x5;
/// `NV01_MEMORY_SYSTEM` (class/cl003e.h).
pub const NV01_MEMORY_SYSTEM: u32 = 0x3e;
/// `NV01_MEMORY_LOCAL_USER` (class/cl0040.h): explicit VRAM.
pub const NV01_MEMORY_LOCAL_USER: u32 = 0x40;
/// `NV01_MEMORY_SYSTEM_OS_DESCRIPTOR` (class/cl0071.h).
pub const NV01_MEMORY_SYSTEM_OS_DESCRIPTOR: u32 = 0x71;
/// `NV01_EVENT_KERNEL_CALLBACK` (nvos.h).
pub const NV01_EVENT_KERNEL_CALLBACK: u32 = 0x78;
/// `NV01_EVENT_OS_EVENT` (nvos.h).
pub const NV01_EVENT_OS_EVENT: u32 = 0x79;
/// `NV01_EVENT_KERNEL_CALLBACK_EX` (nvos.h).
pub const NV01_EVENT_KERNEL_CALLBACK_EX: u32 = 0x7e;
/// `NV01_DEVICE_0` (class/cl0080.h).
pub const NV01_DEVICE_0: u32 = 0x80;
/// `NV20_SUBDEVICE_0` (class/cl2080.h).
pub const NV20_SUBDEVICE_0: u32 = 0x2080;
/// `FERMI_VASPACE_A` (class/cl90f1.h): a GPU VA space.
pub const FERMI_VASPACE_A: u32 = 0x90f1;
/// `KEPLER_CHANNEL_GROUP_A` (class/cla06c.h): a TSG.
pub const KEPLER_CHANNEL_GROUP_A: u32 = 0xa06c;
/// `PASCAL_CHANNEL_GPFIFO_A` (class/clc06f.h).
pub const PASCAL_CHANNEL_GPFIFO_A: u32 = 0xc06f;

/// The GPFIFO channel classes (`class/cl*6f.h`). All take `NV_CHANNEL_ALLOC_PARAMS`, and
/// `alloc` of any of them needs `AllocExt::userd_page`.
pub const CHANNEL_GPFIFO_CLASSES: [u32; 11] = [
    0xa06f, // KEPLER_CHANNEL_GPFIFO_A
    0xa16f, // KEPLER_CHANNEL_GPFIFO_B
    0xa26f, // KEPLER_CHANNEL_GPFIFO_C
    0xb06f, // MAXWELL_CHANNEL_GPFIFO_A
    PASCAL_CHANNEL_GPFIFO_A,
    0xc36f, // VOLTA_CHANNEL_GPFIFO_A
    0xc46f, // TURING_CHANNEL_GPFIFO_A
    0xc56f, // AMPERE_CHANNEL_GPFIFO_A
    0xc86f, // HOPPER_CHANNEL_GPFIFO_A
    0xc96f, // BLACKWELL_CHANNEL_GPFIFO_A
    0xca6f, // BLACKWELL_CHANNEL_GPFIFO_B
];

/// Whether `class` is a GPFIFO channel class.
pub const fn is_channel_class(class: u32) -> bool {
    let mut k = 0;
    while k < CHANNEL_GPFIFO_CLASSES.len() {
        if CHANNEL_GPFIFO_CLASSES[k] == class {
            return true;
        }
        k += 1;
    }
    false
}

/// Classes a tagged client may obtain only through `mem_describe` / `event_alloc`
/// (contract choice, RFC §8.3). `alloc` refuses them with
/// `NV_ERR_INSUFFICIENT_PERMISSIONS`.
pub const REFUSED_ALLOC_CLASSES: [u32; 6] = [
    NV01_MEMORY_SYSTEM,
    NV01_MEMORY_SYSTEM_OS_DESCRIPTOR,
    NV01_EVENT,
    NV01_EVENT_OS_EVENT,
    NV01_EVENT_KERNEL_CALLBACK,
    NV01_EVENT_KERNEL_CALLBACK_EX,
];

// ------------------------------------------------------------------ engines, notifiers

/// `NV2080_ENGINE_TYPE_GRAPHICS` (class/cl2080_notification.h).
pub const NV2080_ENGINE_TYPE_GRAPHICS: u32 = 0x1;
/// `NV2080_ENGINE_TYPE_COPY0` (class/cl2080_notification.h).
pub const NV2080_ENGINE_TYPE_COPY0: u32 = 0x9;
/// `NV2080_NOTIFIERS_RC_ERROR` (class/cl2080_notification.h).
pub const NV2080_NOTIFIERS_RC_ERROR: u32 = 37;

// ------------------------------------------------------------------ controls

/// `NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION` (ctrl/ctrl2080/ctrl2080event.h).
pub const NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION: u32 = 0x2080_0301;
/// `NVA06C_CTRL_CMD_GPFIFO_SCHEDULE` (ctrl/ctrla06c.h).
pub const NVA06C_CTRL_CMD_GPFIFO_SCHEDULE: u32 = 0xa06c_0101;
/// `NVA06C_CTRL_CMD_SET_TIMESLICE` (ctrl/ctrla06c.h).
pub const NVA06C_CTRL_CMD_SET_TIMESLICE: u32 = 0xa06c_0103;
/// `NVA06C_CTRL_CMD_PREEMPT` (ctrl/ctrla06c.h).
pub const NVA06C_CTRL_CMD_PREEMPT: u32 = 0xa06c_0105;
/// `NVA06C_CTRL_CMD_SET_INTERLEAVE_LEVEL` (ctrl/ctrla06c.h).
pub const NVA06C_CTRL_CMD_SET_INTERLEAVE_LEVEL: u32 = 0xa06c_0107;
/// `NVA06C_CTRL_CMD_PROGRAM_VIDMEM_PROMOTE` (ctrl/ctrla06c.h).
pub const NVA06C_CTRL_CMD_PROGRAM_VIDMEM_PROMOTE: u32 = 0xa06c_0109;
/// `NVA06C_CTRL_CMD_MAKE_REALTIME` (ctrl/ctrla06c.h).
pub const NVA06C_CTRL_CMD_MAKE_REALTIME: u32 = 0xa06c_0110;
/// `NVA06F_CTRL_CMD_GPFIFO_SCHEDULE` (ctrl/ctrla06f/ctrla06fgpfifo.h).
pub const NVA06F_CTRL_CMD_GPFIFO_SCHEDULE: u32 = 0xa06f_0103;
/// `NVA06F_CTRL_CMD_SET_INTERLEAVE_LEVEL` (ctrl/ctrla06f/ctrla06fgpfifo.h).
pub const NVA06F_CTRL_CMD_SET_INTERLEAVE_LEVEL: u32 = 0xa06f_0109;

/// Scheduling, interleave, timeslice, runlist and preemption controls refused on tagged
/// objects whatever the parameters (contract choice, RFC §8.6, S-6).
pub const REFUSED_SCHED_CONTROLS: [u32; 8] = [
    NVA06C_CTRL_CMD_GPFIFO_SCHEDULE,
    NVA06C_CTRL_CMD_SET_TIMESLICE,
    NVA06C_CTRL_CMD_PREEMPT,
    NVA06C_CTRL_CMD_SET_INTERLEAVE_LEVEL,
    NVA06C_CTRL_CMD_PROGRAM_VIDMEM_PROMOTE,
    NVA06C_CTRL_CMD_MAKE_REALTIME,
    NVA06F_CTRL_CMD_GPFIFO_SCHEDULE,
    NVA06F_CTRL_CMD_SET_INTERLEAVE_LEVEL,
];

/// `NVA06C_CTRL_CMD_PREEMPT_MAX_MANUAL_TIMEOUT_US` (ctrl/ctrla06c.h) / 1000: the
/// largest `tsg_preempt` timeout.
pub const PREEMPT_MAX_TIMEOUT_MS: u32 = 1000;
/// Smallest `TsgSched::timeslice_us` (contract choice, RFC §5.8).
pub const TIMESLICE_MIN_US: u32 = 256;
/// Largest `TsgSched::timeslice_us` (contract choice, RFC §5.8).
pub const TIMESLICE_MAX_US: u32 = 8000;
/// `NVA06C_CTRL_INTERLEAVE_LEVEL_LOW` (ctrl/ctrla06c.h).
pub const NVA06C_CTRL_INTERLEAVE_LEVEL_LOW: u32 = 0;
/// `NVA06C_CTRL_INTERLEAVE_LEVEL_MEDIUM` (ctrl/ctrla06c.h).
pub const NVA06C_CTRL_INTERLEAVE_LEVEL_MEDIUM: u32 = 1;
/// `NVA06C_CTRL_INTERLEAVE_LEVEL_HIGH` (ctrl/ctrla06c.h).
pub const NVA06C_CTRL_INTERLEAVE_LEVEL_HIGH: u32 = 2;

// ------------------------------------------------------------------ flag fields

/// A `(hi, lo)` bit field, as the headers write `hi:lo`.
pub type Field = (u32, u32);

/// `NVOS04_FLAGS_PRIVILEGED_CHANNEL` (alloc/alloc_channel.h).
pub const NVOS04_FLAGS_PRIVILEGED_CHANNEL: Field = (5, 5);
/// `NVOS04_FLAGS_CHANNEL_DENY_PHYSICAL_MODE_CE` (alloc/alloc_channel.h).
pub const NVOS04_FLAGS_CHANNEL_DENY_PHYSICAL_MODE_CE: Field = (7, 7);
/// `NVOS46_FLAGS_KERNEL_MAPPING` (nvos.h).
pub const NVOS46_FLAGS_KERNEL_MAPPING: Field = (5, 5);
/// `NVOS46_FLAGS_PAGE_KIND_OVERRIDE` (nvos.h).
pub const NVOS46_FLAGS_PAGE_KIND_OVERRIDE: Field = (19, 19);
/// `NVOS46_FLAGS_P2P` (nvos.h).
pub const NVOS46_FLAGS_P2P: Field = (27, 20);
/// `NVOS46_FLAGS_TLB_LOCK` (nvos.h).
pub const NVOS46_FLAGS_TLB_LOCK: Field = (28, 28);
/// `NVOS46_FLAGS_ENABLE_FORCE_COMPRESSED_MAP` (nvos.h).
pub const NVOS46_FLAGS_ENABLE_FORCE_COMPRESSED_MAP: Field = (30, 30);
/// `NVOS46_FLAGS_DEFER_TLB_INVALIDATION` (nvos.h).
pub const NVOS46_FLAGS_DEFER_TLB_INVALIDATION: Field = (31, 31);

/// Mask of a `(hi, lo)` field; `hi >= lo`, both below 32.
pub const fn field_mask(f: Field) -> u32 {
    let width = f.0 - f.1 + 1;
    (if width == 32 {
        u32::MAX
    } else {
        (1u32 << width) - 1
    }) << f.1
}

/// `NVOS46_FLAGS_*` fields `map_va` refuses for tagged clients when non-zero
/// (contract choice, RFC §8.4).
pub const MAP_FLAGS_REFUSED_FIELDS: [Field; 6] = [
    NVOS46_FLAGS_KERNEL_MAPPING,
    NVOS46_FLAGS_PAGE_KIND_OVERRIDE,
    NVOS46_FLAGS_P2P,
    NVOS46_FLAGS_TLB_LOCK,
    NVOS46_FLAGS_ENABLE_FORCE_COMPRESSED_MAP,
    NVOS46_FLAGS_DEFER_TLB_INVALIDATION,
];

/// Union of [`MAP_FLAGS_REFUSED_FIELDS`].
pub const MAP_FLAGS_REFUSED: u32 = field_mask(NVOS46_FLAGS_KERNEL_MAPPING)
    | field_mask(NVOS46_FLAGS_PAGE_KIND_OVERRIDE)
    | field_mask(NVOS46_FLAGS_P2P)
    | field_mask(NVOS46_FLAGS_TLB_LOCK)
    | field_mask(NVOS46_FLAGS_ENABLE_FORCE_COMPRESSED_MAP)
    | field_mask(NVOS46_FLAGS_DEFER_TLB_INVALIDATION);

// ------------------------------------------------------------------ parameter structures

/// A field of a parameter structure as `(byte offset, byte size)`, little endian.
pub type Member = (usize, usize);

/// `NV0080_ALLOC_PARAMETERS` (class/cl0080.h).
pub mod nv0080_alloc {
    use super::Member;
    /// `sizeof`.
    pub const SIZE: usize = 56;
    /// `hTargetClient`.
    pub const H_TARGET_CLIENT: Member = (8, 4);
    /// `hTargetDevice`.
    pub const H_TARGET_DEVICE: Member = (12, 4);
}
/// `NV2080_ALLOC_PARAMETERS` (class/cl2080.h).
pub mod nv2080_alloc {
    /// `sizeof`.
    pub const SIZE: usize = 4;
}
/// `NV_VASPACE_ALLOCATION_PARAMETERS` (nvos.h).
pub mod vaspace_alloc {
    /// `sizeof`.
    pub const SIZE: usize = 56;
}
/// `NV_CHANNEL_GROUP_ALLOCATION_PARAMETERS` (nvos.h).
pub mod tsg_alloc {
    use super::Member;
    /// `sizeof`.
    pub const SIZE: usize = 20;
    /// `engineType`.
    pub const ENGINE_TYPE: Member = (12, 4);
    /// `bIsCallingContextVgpuPlugin`.
    pub const B_IS_CALLING_CONTEXT_VGPU_PLUGIN: Member = (16, 1);
}
/// `NV_CHANNEL_ALLOC_PARAMS` (alloc/alloc_channel.h), for every GPFIFO channel class.
pub mod channel_alloc {
    use super::Member;
    /// `sizeof`.
    pub const SIZE: usize = 368;
    /// `hObjectError`: the bound error notifier.
    pub const H_OBJECT_ERROR: Member = (0, 4);
    /// `flags` (`NVOS04_FLAGS_*`).
    pub const FLAGS: Member = (20, 4);
    /// `engineType`.
    pub const ENGINE_TYPE: Member = (128, 4);
}
/// `NV_MEMORY_ALLOCATION_PARAMS` (nvos.h).
pub mod mem_alloc {
    use super::Member;
    /// `sizeof`.
    pub const SIZE: usize = 128;
    /// `size`.
    pub const SIZE_FIELD: Member = (64, 8);
    /// `offset`: output, the FB offset of the allocation.
    pub const OFFSET: Member = (80, 8);
}
/// `NV2080_CTRL_EVENT_SET_NOTIFICATION_PARAMS` (ctrl/ctrl2080/ctrl2080event.h).
pub mod event_set_notification {
    use super::Member;
    /// `sizeof`.
    pub const SIZE: usize = 20;
    /// `event`.
    pub const EVENT: Member = (0, 4);
}

/// Parameter structure size of the classes the contract names, or `None`.
pub const fn alloc_params_size(class: u32) -> Option<usize> {
    match class {
        NV01_DEVICE_0 => Some(nv0080_alloc::SIZE),
        NV20_SUBDEVICE_0 => Some(nv2080_alloc::SIZE),
        NV01_MEMORY_LOCAL_USER => Some(mem_alloc::SIZE),
        FERMI_VASPACE_A => Some(vaspace_alloc::SIZE),
        KEPLER_CHANNEL_GROUP_A => Some(tsg_alloc::SIZE),
        c if is_channel_class(c) => Some(channel_alloc::SIZE),
        _ => None,
    }
}

/// Parameter structure size of the controls the contract names, or `None`.
pub const fn control_params_size(cmd: u32) -> Option<usize> {
    match cmd {
        NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION => Some(event_set_notification::SIZE),
        // NVA06C_CTRL_GPFIFO_SCHEDULE_PARAMS
        NVA06C_CTRL_CMD_GPFIFO_SCHEDULE => Some(3),
        // NVA06C_CTRL_TIMESLICE_PARAMS
        NVA06C_CTRL_CMD_SET_TIMESLICE => Some(8),
        // NVA06C_CTRL_PREEMPT_PARAMS
        NVA06C_CTRL_CMD_PREEMPT => Some(8),
        // NVA06C_CTRL_INTERLEAVE_LEVEL_PARAMS
        NVA06C_CTRL_CMD_SET_INTERLEAVE_LEVEL => Some(4),
        // NVA06C_CTRL_PROGRAM_VIDMEM_PROMOTE_PARAMS
        NVA06C_CTRL_CMD_PROGRAM_VIDMEM_PROMOTE => Some(8),
        // NVA06C_CTRL_MAKE_REALTIME_PARAMS
        NVA06C_CTRL_CMD_MAKE_REALTIME => Some(1),
        // NVA06F_CTRL_GPFIFO_SCHEDULE_PARAMS
        NVA06F_CTRL_CMD_GPFIFO_SCHEDULE => Some(3),
        // NVA06F_CTRL_INTERLEAVE_LEVEL_PARAMS
        NVA06F_CTRL_CMD_SET_INTERLEAVE_LEVEL => Some(4),
        _ => None,
    }
}

/// `Nvc06fControl.GPGet` (class/clc06f.h): byte offset in the USERD page.
pub const USERD_GP_GET: usize = 0x88;
/// `Nvc06fControl.GPPut` (class/clc06f.h): byte offset in the USERD page.
pub const USERD_GP_PUT: usize = 0x8c;

/// Little-endian read of a field. Bytes past the end of `p` read as 0; callers check
/// `p.len()` first.
pub fn rd(p: &[u8], f: Member) -> u64 {
    let mut v = 0u64;
    let mut k = f.1;
    while k > 0 {
        k -= 1;
        let b =
            f.0.checked_add(k)
                .and_then(|i| p.get(i))
                .copied()
                .unwrap_or(0);
        v = (v << 8) | u64::from(b);
    }
    v
}

/// Little-endian write of a field. Bytes past the end of `p` are skipped.
pub fn wr(p: &mut [u8], f: Member, v: u64) {
    for k in 0..f.1.min(8) {
        if let Some(b) = f.0.checked_add(k).and_then(|i| p.get_mut(i)) {
            *b = (v >> (8 * k)) as u8;
        }
    }
}
