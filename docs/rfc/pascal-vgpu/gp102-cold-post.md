# Pascal (GP102) cold POST after Secondary Bus Reset (specification)

Date: 2026-12-06. Status: RFC. **Reviewed 2026-12-06 by a third-party clean-room reviewer: approve with changes.** The Review edits in §20 are normative. Where they conflict with §0-§19, §20 wins. An implementation of this spec exists and is in hardware testing; it will be submitted as a PR for #488 once §17.3 passes.
Context: milestone M3 and issue #488. Overview, milestones and provenance: [`README.md`](README.md).
Upstream pinned: `nvdriver/nvdriver` master `3ab7efc6`.

This is a behavioural specification. It contains no code and no closed-binary references. Every statement cites a public source from §19, or is marked **OPEN** (not specifiable from public sources) or **POLICY** (our own engineering choice, which reviewers may change).

## 0. Summary

- On GM20x and later, NVIDIA moved device initialisation (devinit) onto the PMU falcon. The devinit scripts are signed and run on the PMU so they can program protected registers, such as the thermal-shutdown setup. The host CPU cannot run them itself on Pascal. (Sources: open-gpu-doc Falcon-Security; nova-core `devinit.rst`; nouveau `gm200_devinit_post`.)
- Cold POST on GP102 is therefore not a host-side script interpreter. It is a **loader**. It must do six things:
  1. read the VBIOS;
  2. find the PMU DEVINIT application in the BIT Falcon Ucode table;
  3. upload it to the PMU over the falcon PIO ports, with its code section tagged secure;
  4. copy the devinit tables and boot scripts into PMU data memory;
  5. start the PMU and wait for the completion flag;
  6. then start the PRE_OS application, which keeps the fans under control until the full PMU firmware is loaded.
- **No extracted NVIDIA firmware is needed for cold POST.** The DEVINIT and PRE_OS ucode are on the board, in the VBIOS. The falcon hardware checks their signatures. The VPR scrubber that runs next comes from linux-firmware. The opaque extraction pack (`gp10x.fw`) is used only by nvdriver's existing ACR/LS bring-up, after the hand-off. That step is unchanged.
- A host-side devinit script **parser** is still specified (§7). It validates and traces the scripts before they go to the PMU, gives diagnostics, and allows a gated, experimental host execution of non-privileged scripts later. For the POST itself it runs in parse-only mode.
- Hand-off point: the card is in the same observable state as one the system firmware POSTed (§9). From there nvdriver's existing Maxwell/Pascal pre-GSP bring-up runs unchanged.
- Acceptance: 100 consecutive SBR, bind, cold POST, full bring-up and smoke-test cycles on our lab host, with no failure, no host hang and no power cycle (§17).

## 1. Problem

- Our host slice cycle ([`mdev-host.md`](mdev-host.md) §9) does a Secondary Bus Reset (SBR) of the GPU's upstream bridge before every start. After a reset or a cold boot without option-ROM execution, a Pascal card reads (black-box observations in #488):
  - `0x2240c` bit 1 = 0;
  - `0x100ce0` LOCAL_MEMORY_RANGE = 0;
  - `0x000200` PMC_ENABLE = `0x40002020`.
- nvdriver's Pascal path then sees 0 bytes of VRAM and gives up (#488).
- Upstream merged a GP104-only devinit path on 2026-12-05 (#547). Following nvdriver's process, it was derived from static analysis of NVIDIA's driver. Our clean-room rules exclude that source for our contributors (README).
- This spec defines an independent implementation for GP102 from public sources only. It is written to generalise to the GP10x family. Our implementers do not read the bodies of #547, `src/gpu/vbios_devinit.rs` or `kernel/devinit_bringup.rs`.

## 2. Public background the design rests on

| Fact | Source |
|---|---|
| Devinit is a script of register operations run by an interpreter ("devinit engine"). The engine on GM20x+ is ucode stored in the VBIOS and run on the PMU. | open-gpu-doc `Devinit/devinit.xml` topic "Devinit Engine Description"; nova `devinit.rst` |
| "Devinit scripts are signed and executed on the PMU so that these scripts can configure protected registers like thermal shutdown parameters." Thermal-shutdown setup and I2C writes are writable only from a secure falcon context from GM20x. | open-gpu-doc `Falcon-Security` |
| HS mode is entered by tagging IMEM blocks secure, providing an NVIDIA signature and starting the falcon. The hardware validates it. | open-gpu-doc `Falcon-Security`; nova `falcon.rst` |
| Devinit opcodes `INIT_NV_PRIVLEVEL_DOWNGRADE/RESTORE` (0xad/0xae) change the privilege level of EXT transactions. They exist only in an engine running at PL3. | `devinit.xml` |
| nouveau POSTs GP102 by uploading VBIOS PMU application type 0x04 (DEVINIT) with a secure code section, copying the BIT 'I' devinit-tables and boot-scripts blobs into DMEM, starting the PMU and polling a scratch register. It then starts application type 0x01 (PRE_OS). | nouveau `nvkm/subdev/devinit/gm200.c`; chip table `nv132_chipset.devinit = gm200_devinit_new` |
| nouveau decides whether to POST from `0x2240c` bit 1 ("set by devinit, and flips back to 0 on suspend"). | nouveau `devinit/gf100.c` `gf100_devinit_preinit` |
| After POST, nouveau checks VPR (`0x100cd0`) and runs the NVDEC scrubber (`nvidia/gp102/nvdec/scrubber.bin` from linux-firmware) if VPR is locked. | nouveau `fb/gp102.c`, `fb/base.c` `nvkm_fb_mem_unlock`, `engine/device/base.c` `nvkm_device_preinit` |
| VBIOS layout: IFR header, PCI expansion ROM images, PCIR, NPDE, BIT. | nova `vbios.rst`; open-gpu-doc `BIOS-Information-Table`; nouveau `bios/shadow*.c`, `image.c`, `pcir.c`, `npde.c` |

## 3. Architecture

A new, self-contained module, working name `pascal_post`. It owns no RM state. It is invoked before any VRAM-size read on the Maxwell/Pascal pre-GSP path. Components:

| Component | Responsibility | Pure? |
|---|---|---|
| `RomSource` | Acquire raw VBIOS bytes from one source (PROM, PCI ROM BAR, ACPI `_ROM`, PRAMIN, cache) | No (MMIO/ACPI) |
| `RomImage` | Parse the IFR header, image chain, PCIR/NPDE, checksum, pointer adjustment, BIT | Yes |
| `BitTables` | Typed views of BIT tokens 'I', 'p', 'i', 'M', 'P' | Yes |
| `FalconUcodeTable` | Parse the Falcon Ucode table and descriptors; select the DEVINIT and PRE_OS apps | Yes |
| `ScriptEngine` | Devinit script parser, validator and tracer, with an optional gated host executor (§7) | Yes (executor goes through a `RegIo` trait) |
| `PmuPio` | Falcon reset, IMEM/DMEM PIO upload, DMEM read, start, halt/scratch polling, on the PMU at BAR0 `0x10a000` | No |
| `PostSequencer` | State machine in §8, with deadlines | Logic is pure over `RegIo` + `Clock` traits |
| `ThermalGuard` | Temperature sampling and limits (§12) | Over `RegIo` |
| `PostReport` | Result record, bring-up notes, sysfs/debugfs export | Yes |

All MMIO goes through one `RegIo` trait: `rd32(addr) -> u32`, `wr32(addr, val)`. Unit tests supply a fake device model (§17.1).

## 4. Deciding whether to POST

Inputs, read-only:
- `B0 = rd32(0x000000)` (PMC_BOOT_0). Chipset = `(B0 >> 20) & 0x1ff`. GP102 = `0x132`. Family GP10x = `0x130..0x13f`. (nouveau `engine/device/base.c` switch)
- `D = rd32(0x2240c)`. Posted flag = bit 1.
- `M = rd32(0x100ce0)`. VRAM present = `M != 0`. The size formula is in §9.

Decision:

| bit 1 | `M` | Action |
|---|---|---|
| 1 | ≠ 0 | **Posted.** Skip POST and report `AlreadyPosted`. |
| 0 | 0 | **Cold.** Run POST. |
| 0 | ≠ 0 | **Ambiguous.** nouveau notes that some VBIOSes don't set bit 1. Running devinit twice "may have detrimental effects" (nouveau `gf100_devinit_preinit`). **POLICY:** treat as posted, warn, skip POST. |
| 1 | 0 | **Inconsistent.** Fail with `InconsistentPostState`. Require a fresh SBR. |

Never run DEVINIT on a card the table classifies as posted. This holds even when a module parameter asks for a force-POST. **POLICY:** there is no force-POST knob. On a cold card it is redundant, and on a posted one it is unsafe.

**OPEN-1.** Whether an SBR on GP102 actually clears `0x2240c` bit 1 and `0x100ce0`. #488 reports only cold boot. Measure it on our lab host with a read-only probe before and after one SBR (§17.3 step 0).

## 5. VBIOS acquisition

### 5.1 Sources and order

| Order | Source | When usable | Notes |
|---|---|---|---|
| 1 | In-memory cache (`RomCache`) | Second and later binds in the same module lifetime | Keyed by PCI BDF + subsystem IDs + ROM version + SHA-256 of the image. Re-validated each use (§5.4). |
| 2 | PROM, BAR0 `0x300000..0x3fffff` (1 MiB window) | Always, including cold | Disable the PCI ROM shadow first: clear bit 0 of the config mirror at BAR0 `0x088050`. Restore it on exit, on every path including errors. 32-bit reads only. (nouveau `shadowrom.c`, `pci/base.c` `nvkm_pci_rom_shadow`, `pci/gp100.c` cfg base `0x088000`) |
| 3 | PCI ROM BAR (`pci_enable_rom`/`pci_map_rom`) | When the platform exposes it | Fallback only. On a boot-VGA device the kernel may return the legacy shadow copy at 0xC0000, which can be a modified runtime image. |
| 4 | ACPI `_ROM` | Laptops/MXM only | Fetch in 4 KiB chunks. Require a valid checksum. (nouveau `shadowacpi.c`) Not expected on desktop or server boards. |
| 5 | PRAMIN (BAR0 `0x700000` window, base in `0x001700`) | **Only on an already-posted card with display enabled** | Display-disable check: `0x021c04` bit 0 (GM100+). Window-valid check: `0x619f04` bit 3, target bits 1:0 = 1 (VRAM). Not usable after SBR, because VRAM is untrained. (nouveau `shadowramin.c`) **POLICY:** never used by the cold path. Allowed only to seed the cache at first bind of a firmware-POSTed card, and only if PROM fails. |

**POLICY:** PROM is authoritative. Read it once at first bind, validate it, cache it. Later SBR cycles use the cache, so PROM reads leave the hot path.

### 5.2 IFR header and PCI ROM offset (PROM source only)

From nova `vbios.rst` and nouveau `shadowrom.c`:
- If `rd16(0) == 0xAA55`, the PCI ROM starts at offset 0.
- Otherwise read `FIXED0 = rd32(0x00)`. It must be `0x4947564E` ("NVGI"). Then `VERSIONSW = (FIXED1 >> 8) & 0xff`:
  - **v1, v2:** `FIXED_DATA_SIZE = (FIXED1 >> 16) & 0x7fff`. ROM offset = `rd32(FIXED_DATA_SIZE + 4)`.
  - **v3:** `TOTAL = FIXED2 & 0xfffff`. Directory = `rd32(TOTAL) + 4096`. `rd32(dir)` must equal `0x44524652` ("RFRD"). ROM offset = `rd32(dir + 8)`.
  - **Other versions:** error `UnsupportedIfr`.
- The offset must be 4-byte aligned and `< 0x100000`. The signature at the offset must be `0xAA55`.

### 5.3 Image chain

Per image at `base` (PCI Firmware spec plus NVIDIA extensions; nouveau `image.c`, `pcir.c`, `npde.c`):
- `rd16(base) ∈ {0xAA55, 0xBB77, 0x4E56}`.
- `pcir = base + rd16(base + 0x18)`. `rd32(pcir) ∈ {"PCIR", "RGIS", "NPDS"}`. Fields:
  - `+0x04` vendor (must be `0x10de` for image 0);
  - `+0x06` device ID (must match the PCI device ID for image 0, **POLICY**);
  - `+0x0a` header length (u16);
  - `+0x10` image length in 512-byte units;
  - `+0x14` code type;
  - `+0x15` bit 7 = last image.
- If code type ≠ `0x70`, an NPDE may follow at `align16(pcir + hdrlen)`. Its signature is "NPDE". It overrides the length (`+0x08` × 512) and last flag (`+0x0a` bit 7).
- Type-0x00 image: the byte sum over the whole image must be 0 mod 256. On failure: error from PROM, ACPI and cache; a scoring penalty only from rw sources (nouveau `shadow.c`).
- Walk at most 16 images (**POLICY**). Stop at the last flag. Every computed range must lie inside the acquired buffer.

### 5.4 Pointer adjustment and BIT

- Record `image0_len` and the base of the first image of type `0xE0` (`imaged_base`), if one exists.
- A 16- or 32-bit table pointer `p` with `p >= image0_len` resolves to `p - image0_len + imaged_base`. This applies only when an `0xE0` image exists. (nouveau `bios/base.c` `nvbios_addr`)
- The BIT document gives an equivalent rule: add the UEFI image length when the pointer is past the PC-compatible image.
- The implementation uses the nouveau form. A unit test checks that both forms agree on layout `[0x00][0x03][0xE0…]`.
- BIT header: search for bytes `FF B8 'B' 'I' 'T'` (`0xB8FF` + "BIT\0").
  - Header (BIT spec): `+0` ID u16, `+2` "BIT\0", `+6` BCD version u16, `+8` header size u8 (12), `+9` token size u8 (6), `+10` token count u8, `+11` checksum.
  - Tokens start at `bit + header_size`. nouveau hard-codes 12; **POLICY:** use the header field and require ≥ 12.
- Token (6 bytes): `id u8`, `version u8`, `size u16`, `pointer u16`. A null pointer means the token is absent.
- Cache re-validation per use: recompute the SHA-256 of the cached bytes, and compare PCI device/subsystem IDs and the `rd32(PROM header)` of the first 4 KiB. **POLICY:** a 4 KiB PROM read per bind costs about 1k MMIO reads and is the cheap way to notice a reflash.

### 5.5 Tokens used

| Token | Version | Use | Layout (BIT spec; nouveau) |
|---|---|---|---|
| `'i'` (0x69) | ≥ 2, size ≥ 5 | VBIOS version for logs and core-level checks | `+3` major, `+2` chip, `+1` minor, `+0` micro, `+4` patch |
| `'I'` (0x49) BIT_NVINIT_PTRS | 1, size ≥ 0x1c | Devinit tables and boot scripts | u16 fields: `+0x00` script table; `+0x02` macro index; `+0x04` macro; `+0x06` condition; `+0x08` I/O condition; `+0x0a` I/O flag condition; `+0x0c` function table; `+0x0e` VBIOS private boot script; `+0x10` data arrays table; `+0x12` PCIe settings script; `+0x14`/`+0x16` devinit tables ptr/size; `+0x18`/`+0x1a` boot scripts ptr/size; `+0x1c` NVLink cfg; `+0x1e`/`+0x20` non-GC6 boot scripts ptr/size |
| `'p'` (0x70) BIT_FALCON_DATA | 2, size ≥ 4 | Falcon Ucode table pointer | `+0` u32 pointer |
| `'M'` (0x4d) | 1 or 2 | Memory strap count/xlat (used by `XMEMSEL` opcodes in the parser) | nouveau `ramcfg.c` |
| `'P'` (0x50) | 2 | Rammap/perf (parser only; §11) | nouveau `rammap.c` |

### 5.6 Falcon Ucode table (BIT 'p' v2)

From envytools `nvbios/p.c` and nouveau `bios/pmu.c`. Header at `T`:
- `+0` version (must be 1);
- `+1` header length;
- `+2` entry length;
- `+3` entry count;
- `+4` descriptor version;
- `+5` descriptor size.

Entry `i` at `T + hlen + i*elen`:
- `+0` application ID;
- `+1` target ID;
- `+2` u32 descriptor pointer.

Application IDs: `0x01` PRE_OS, `0x04` DEVINIT. Target: PMU. Select the **first** entry with the wanted application ID and a non-null pointer (nouveau order). Fail if none is found.

Descriptor v1 at `d` (0x30 bytes; field names from envytools):

| Off | Field | Use |
|---|---|---|
| 0x00 | stored_size | Must equal uncompressed_size, otherwise `CompressedUcodeUnsupported` (**OPEN-4**) |
| 0x04 | uncompressed_size | |
| 0x08 | virtual_entry | PMU start PC (`init_addr`) |
| 0x0c | interface_offset | DMEM address of the application interface (`args_addr`) |
| 0x10 | imem_phys_base | |
| 0x14 | imem_load_size | |
| 0x18 | imem_virt_base | |
| 0x1c | imem_sec_base | |
| 0x20 | imem_sec_size | |
| 0x24 | dmem_offset | Offset of the data section inside the image |
| 0x28 | dmem_phys_base | |
| 0x2c | dmem_load_size | |

The image starts at `img = d + desc_size`. nouveau assumes 0x30; **POLICY:** use the table's desc_size, require it to be 0x30 for desc version 1, and reject other versions (**OPEN-4**). Derived values (nouveau `nvbios_pmuRm`):
- non-secure ("boot") code: ROM `img`, PMU address `imem_phys_base + imem_virt_base`, size `imem_sec_base - imem_virt_base`;
- secure code: ROM `img + boot_size`, PMU address `boot_pmu + boot_size`, size `imem_sec_size`;
- data: ROM `img + dmem_offset`, PMU address `dmem_phys_base`, size `dmem_load_size`.

Validation: every section must lie inside the image. Sizes must be multiples of 4. `boot_size + sec_size` must fit IMEM, and the data section must fit DMEM. Read IMEM/DMEM sizes from the falcon HWCFG register (**OPEN-5**: offset and encoding for the GP102 PMU are not in a public doc I could verify. Until then, use **POLICY** bounds of 64 KiB IMEM and 64 KiB DMEM and treat a larger request as `OversizedUcode`). Implementers must not interpret ucode bytes. They are copied verbatim (§10).

## 6. Data the PMU needs besides the ucode

- From BIT 'I': the devinit tables blob (`+0x14` ptr, `+0x16` len) and the boot-scripts blob (`+0x18` ptr, `+0x1a` len). Both pointers are 16-bit and are adjusted per §5.4. Lengths must be > 0, multiples of 4 (**POLICY**: pad with zeros to a multiple of 4 and log it) and inside the image.
- The **non-GC6** boot-scripts segment (`+0x1e/+0x20`) is not uploaded by nouveau. **OPEN-6:** whether a full cold POST also needs it. Default: do not upload it, matching nouveau. Record both values in the report.

## 7. Devinit script engine (host side)

### 7.1 Role

| Mode | Used by cold POST? | Behaviour |
|---|---|---|
| `Parse` | **Yes** (validation gate) | Walks the boot-scripts blob and every script reachable from the script table without touching hardware. Proves that every opcode is known for the core level, that every length stays in bounds and that every jump/sub target is valid. Output: an opcode histogram and a reachability set. |
| `Trace` | Diagnostics (debugfs) | `Parse` plus a human-readable listing, without register values read from hardware. |
| `Execute` | **No** | Host execution through `RegIo`. Off by default. Gated by a module parameter that refuses to run on GM20x+ boot scripts. Kept for later host-run, non-privileged scripts such as nouveau's GP100/GP102 rammap scripts (§11). |

Why parse at all? The PMU engine is opaque to us. A blob the host cannot parse is a strong sign of a corrupt or mismatched VBIOS, so we refuse to start the PMU on one. **POLICY:** an unknown opcode in `Parse` mode is a hard error, `ScriptUnknownOpcode{offset, opcode}`. Exception: opcodes in the official spec's "supported at core86" set are known even when we do not implement them for `Execute`.

### 7.2 Machine model (official spec, `devinit.xml`)

- State: `offset` (current script byte), condition flag `C ∈ {perform, skip}`, a repeat stack, a call stack and a step counter.
- Each opcode has a condition-flag class:
  - `honors`: no effect when `C = skip`;
  - `skipswrite` / `skipsrw` / `skipsarraywrite`: still parses its operands, but writes nothing when `C = skip`;
  - `failsets`: sets `C = skip` if its test fails, otherwise leaves `C` unchanged;
  - `inverts`: NOT;
  - `clears`: RESUME sets `perform`;
  - `ignores`: runs regardless of `C`.
- Sub-scripts (`INIT_SUB` 0x6b, `INIT_SUB_DIRECT` 0x5b): the PMU engine saves and restores `C` across a sub-script. The RM engine does not ("Sub scripts and the Condition Flag"). **POLICY:** our engine follows the **PMU engine** semantics, because the PMU runs these scripts on Pascal.
- `INIT_DONE` (0x71) ends the current script. `INIT_DONE_CONDITION` (0x5d) ends it if `C = perform`. `INIT_JUMP` (0x6a, script index) and `INIT_JUMP_DIRECT` (0x5c, absolute offset) replace the current script. `INIT_JUMP_REL` (0x89) is relative to the byte after the displacement and is signed. None of them jumps when `C = skip`.
- `Parse` mode follows both paths of every conditional: it visits jump/sub targets and also the fall-through.
- Engines "must not interpret" scripts beyond the listed exceptions (topic "Devinit Engine Interpreting"). Our `Execute` mode applies the same rule.

### 7.3 Opcode set for Pascal

The official spec tags each opcode with core levels `nv1 … core88`. **OPEN-2:** the mapping of Pascal to `core86` is inferred, not documented. The VBIOS major version byte from BIT 'i' is `0x86` on Pascal boards (#488 reports `86.04.26.00.AE`), and the spec's core levels follow the same numbering. Confirm by reading BIT 'i' on our card. The engine takes the core level as a parameter: `core = 'i'.major` if it is in {0x80..0x88}, otherwise `UnsupportedCore`.

Supported at core86 (112 opcodes, computed from `devinit.xml` history). Lengths are in bytes: fixed part + per-entry array:

| Op | Name | Len | CF |
|---|---|---|---|
| 0x10-0x1e | `*_STREAM` family (NV_REG/ZM_REG/SETBITS/RESETBITS/CRTC/INDEX_IO/IO/SKIP/SPAN/DISPLAY_METHOD) | per spec (stream data follows) | various |
| 0x20-0x2e | `*_UNCOUPLED`, `NV_REG_READ`, `CRTC_READ`, `DISPLAY_METHOD_UNCOUPLED` | 3-10 | various |
| 0x31 | RESTRICT_PROG | 15+4N | skipswrite |
| 0x32 | IO_RESTRICT_PROG | 11+4N | skipswrite |
| 0x33 / 0x36 | REPEAT / END_REPEAT | 2 / 1 | ignores |
| 0x35 | FUNCTION | 2 | honors |
| 0x38 | NOT | 1 | inverts |
| 0x39 | IO_FLAG_CONDITION | 2 | failsets |
| 0x3a | GENERIC_CONDITION | 3 (+len for unknown IDs) | ignores |
| 0x3b / 0x3c | RESETBIT / SETBIT_CRTC_OUTDEV | 2 | ignores |
| 0x47 / 0x48 | RESETBITS_NV_REG / SETBITS_NV_REG | 9 | skipswrite |
| 0x4c / 0x4d / 0x4e | NV_ALTERNATING_I2CREG / ZM_ALTERNATING_I2CREG / ZM_AUTOINC_I2CREG | 4+3N / 4+2N / 4+N | honors |
| 0x51 / 0x52 / 0x53 / 0x54 | INDEXED_CRTC / CRTC / ZM_CRTC / CRTC_ZM_ARRAY | 5+N / 4 / 3 / 2+2N | mixed |
| 0x55 / 0x56 | POLL (I/O cond) / POLL_NV (cond, timeout ×100 ms) | 3 | failsets |
| 0x57 / 0x74 | TIME_MSEC / TIME (µs) | 3 | honors |
| 0x58 | REG_ARRAY | 6+4N | honors |
| 0x59 | IO_RESTRICT_PROG_WM | 15+4N | skipsrw |
| 0x5a | POLL_I2C | 7 | failsets |
| 0x5b / 0x5c / 0x5d | SUB_DIRECT / JUMP_DIRECT / DONE_CONDITION | 3 / 3 / 1 | honors |
| 0x5e | I2C_CONDITION | 6 | failsets |
| 0x61 / 0x62 / 0x69 / 0x78 | ZM_IO / ZM_INDEX_IO / IO / INDEX_IO | 4 / 5 / 5 / 6 | mixed |
| 0x63 / 0x9e | COMPUTE_MEM / MEM_INFO | 1 | ignores |
| 0x6a / 0x6b | JUMP / SUB (script index) | 2 | honors |
| 0x6e | NV_REG (`R = (R & mask) \| data`, mask = bits kept) | 13 | skipswrite |
| 0x6f | MACRO (8-byte entries addr,data in macro table) | 2 | honors |
| 0x71 / 0x72 | DONE / RESUME | 1 | ignores / clears |
| 0x75 / 0x76 | CONDITION (12-byte entries reg,mask,value) / IO_CONDITION (5-byte entries) | 2 | failsets |
| 0x7a | ZM_REG | 9 | honors |
| 0x7b-0x82 | AND/OR/XOR/SHIFT (32-bit and byte) on data buffer | 3-6 | honors |
| 0x83 / 0x84 | RESETBITS / SETBITS_CRTC | 3 | skipswrite |
| 0x87 | XMEMSEL_PLLID (N = MemoryStrapDataCount) | 2+4N | skipswrite |
| 0x88 | PLLID | 6 | honors |
| 0x89 | JUMP_REL | 2 | honors |
| 0x8a | IO_RESTRICT_PLLID | 8+4N | skipswrite |
| 0x8b | BREAK (must not appear in production) | 1 | honors |
| 0x8c / 0x8d | RESET_BEGUN / RESET_END | 1 | ignores |
| 0x8e | GPIO_ALL | 1 | honors |
| 0x8f | XMEMSEL_ZM_NV_REG_ARRAY (count × MemoryStrapDataCount words) | 7+4·count·N | skipsarraywrite |
| 0x90 | DIRECT_COPY_NV_REG | 9 | skipswrite |
| 0x91 | ZM_REG_REITERATE | 6+4N | honors |
| 0x95 | DISPLAY_METHOD | 9 | skipswrite |
| 0x96 | INDEX_BYTE_ARRAY_NV_REG | 17 | skipswrite |
| 0x97 | ADD_NV_REG | 13 | skipswrite |
| 0x98 / 0x99 | DPCD_REG / ZM_DPCD_REG | 6+2N / 6+N | skipswrite |
| 0x9a | I2C16_CONDITION | 7 | failsets |
| 0x9b / 0x9c | OBTAIN / RELEASE_HW_MUTEX | 5 | failsets / honors |
| 0x9d | EXEC_PMU_ROUTINE | 5 | honors |
| 0xa6 / 0xa7 | POLL_DPCD_REG / DPCD_CONDITION | 8 / 7 | skipswrite |
| 0xa8 / 0xa9 | GPIO_INCLUDE / EXCLUDE_ARRAY | 2+N | honors |
| 0xaa | VDT (PMU sets NVVDD) | 4 | failsets |
| 0xab | NOP | 1 | ignores |
| 0xac | NV_REG_CONDITION_DIRECT | 13 | failsets |
| 0xad / 0xae | NV_PRIVLEVEL_DOWNGRADE / RESTORE | 1 | failsets |
| 0xaf | NV_REG_ARRAY_REITERATE | 3+4·count+4·count·reiterate | failsets |
| 0xb3 | ZM_ALTERNATING16_I2CREG | 4+3N | honors |

- The exact semantics of each opcode are those of `devinit.xml`, which is normative.
- The parser needs only lengths and control flow. The table above was computed from `devinit.xml` and cross-checked against envytools `nvbios.c` and nouveau `init.c`.
- Multi-dimensional arrays are taken from envytools/nouveau: 0x8f uses `count` × strap count; 0xaf uses `count` addresses, then `reiterate × count` data words.
- 0xb0 TSOSC, 0xb1 POLL_NV_COND and 0xb4 I2C_WORD_CONDITION are core88+ (Volta) and are **not** in the Pascal set. Seeing one at core86 is `ScriptUnknownOpcode`.

Known discrepancies between public sources, which the implementation must resolve as stated:

| Op | Conflict | Resolution |
|---|---|---|
| 0x5a | Official spec: INIT_POLL_I2C (7 bytes). envytools and nouveau: ZM_REG_INDIRECT (7 bytes). nouveau also writes to the VBIOS offset instead of the register (a nouveau bug against envytools). | Length 7 either way. Semantics: official for core ≥ 6. **OPEN-3:** confirm by parse coverage on our VBIOS. |
| 0x73 | Official: INIT_STRAP_RESTRICT, deprecated after nv5. nouveau: STRAP_CONDITION on `0x101000`, 9 bytes. | Length 9. Unknown at core86 means a parse error. |
| 0x6d | Official: deprecated MEM_RESTRICT. nouveau: RAM_CONDITION. | Same as 0x73. |
| 0x37, 0x49, 0x4a, 0x4b, 0x4f, 0x50, 0x5f, 0x65, 0x77, 0x79, 0x92 | Deprecated or core ≤ 5 only | Not in the Pascal set |

Safety limits (**POLICY**):
- at most 1,000,000 opcode steps per top-level script;
- call depth ≤ 8;
- repeat nesting ≤ 4;
- every operand read is bounds-checked against the image;
- a jump into the middle of an opcode is not detected (the format can't express it), but a target outside a known script region is `ScriptBadTarget`;
- `Execute` mode enforces a register write allowlist supplied by the caller and refuses `0xad`/`0xae`, `0x9b..0x9d` and `0xaa` (PMU-only operations).

## 8. POST sequence (PMU hand-off)

Preconditions:
- the caller holds exclusive BAR0 access;
- bus mastering is **not** needed: all uploads are PIO;
- §4 says cold;
- §5 gave a validated image;
- §7 `Parse` passed on the boot-scripts blob and on the script table.

PMU falcon base `F = 0x10a000`. Register offsets are relative to `F` (envytools `falcon/io.rst`, nouveau `falcon/gm200.c`, `falcon/gp102.c`, `devinit/gm200.c`):

| Off | Name used here | Use |
|---|---|---|
| 0x014 | IRQMCLR | Clear all IRQ enables on disable |
| 0x040 | SCRATCH0 (mailbox) | DEVINIT completion handshake |
| 0x048 | IRQ mode bits 1:0 | Cleared on disable |
| 0x084 | SCRATCH3 | Holds `PMC_BOOT_0` after enable (nouveau writes it) |
| 0x100 | CPUCTL | Bit 1 STARTCPU (write); bit 4 HALTED (read); bit 6 selects the alias at 0x130 |
| 0x104 | BOOTVEC | Start PC |
| 0x10c | DMACTL | Bits 1, 2 = IMEM/DMEM scrubbing busy; written 0 before start |
| 0x180 / 0x184 / 0x188 | IMEMC / IMEMD / IMEMT | Code port: control (bit 24 auto-increment write, bit 28 secure tag, address), data, tag (address >> 8 per 256-byte block) |
| 0x1c0 / 0x1c4 | DMEMC / DMEMD | Data port: control (bit 24 auto-increment write, address), data |
| 0x3c0 | ENGINE reset | Bit 0 pulse = falcon engine reset (GP102) |

Steps. Each step has a deadline (§15). Any failure stops the sequence (§13).

1. **Thermal pre-check** (§12). A sensor that is valid and reads above the limit gives `TooHot`.
2. **PMU reset** (nouveau `gm200_flcn_disable` + `gp102_flcn_reset_eng` + `gm200_flcn_enable`):
   1. clear `F+0x048` bits 1:0, then write `0xffffffff` to `F+0x014`;
   2. set `F+0x3c0` bit 0, wait 10 µs, clear bit 0;
   3. write `0` to `F+0x040`, then poll until `F+0x10c & 0x6 == 0`, within 10 ms (`PmuScrubTimeout`);
   4. write `rd32(0x000000)` to `F+0x084`.
   - GP102 does not toggle the PMC_ENABLE PMU bit (`0x200` bit 13) in nouveau; the cold value already has it set (#488). **POLICY:** verify that bit 13 is set and fail with `PmuNotEnabled` if it is not. Do not set it ourselves (**OPEN-7**).
3. **Upload DEVINIT code** (nouveau `pmu_code`):
   1. non-secure section: write `0x01000000 | boot_pmu` to IMEMC;
   2. for each 4-byte word `i`: when `(i & 0xff) == 0`, write `(boot_pmu + i) >> 8` to IMEMT; then write the word to IMEMD;
   3. pad with zero words to a 256-byte boundary;
   4. secure section: same, with IMEMC = `0x01000000 | 0x10000000 | sec_pmu`.
4. **Upload DEVINIT data** (`pmu_data`): write `0x01000000 | data_pmu` to DMEMC, then the words to DMEMD.
5. **Locate argument slots** (`pmu_args`). DMEM reads:
   1. write DMEMC = `args + 0x08` and read `base = DMEMD`;
   2. write DMEMC = `base + 0x08` and read `tables_dst = DMEMD`;
   3. likewise with `+0x10` for `scripts_dst`.
   - Validate both destinations: inside DMEM, and `dst + len` fits (`BadInterface`).
6. **Upload devinit tables** to `tables_dst` and **boot scripts** to `scripts_dst` (DMEM auto-increment writes).
7. **Start:**
   1. write `0x00005000` to `F+0x040`;
   2. write `exec_pc` to BOOTVEC;
   3. write `0` to DMACTL;
   4. write `0x2` to CPUCTL (or to the `F+0x130` alias if CPUCTL bit 6 is set; nouveau `nvkm_falcon_v1_start`).
8. **Wait for completion:** poll `F+0x040 & 0x00002000` every ≥ 1 ms, up to 2000 ms (nouveau budget).
   - On timeout, read CPUCTL. If HALTED is set, the error is `DevinitHalted{scratch0}`; otherwise `DevinitTimeout{scratch0}`.
   - **OPEN-8:** the meaning of the other `SCRATCH0` bits (for example an error code) is not public. Log the raw value.
9. **Check the POST result:**
   - `0x2240c` bit 1 must now be 1. If not, `PostFlagNotSet`; nouveau tolerates this, but **POLICY:** we require it, because we observed the bit on this chip family in #488.
   - `0x100ce0` must be ≠ 0 (`NoVram`).
10. **PRE_OS:**
    - repeat steps 2-4 and 7 for application `0x01`, with no argument tables and no completion wait;
    - nouveau runs it without waiting. **POLICY:** after 50 ms, require CPUCTL HALTED = 0 (`PreOsNotRunning`, a warning, not fatal: fan control then falls back to whatever devinit left; §12);
    - if the PRE_OS entry is absent, warn `NoPreOs` and continue.
11. **Thermal post-check** (§12) for a 2 s window.
12. **Report** (§9) and return to the caller.

Implementers copy every ucode, table and script byte verbatim from the validated image. They never patch, decode or disassemble ucode bytes.

## 9. Hand-off postconditions (contract to nvdriver's existing init)

On success `PostReport` contains:
- source used, image SHA-256, VBIOS version, core level;
- DEVINIT and PRE_OS descriptor summaries (sizes and addresses, no bytes);
- time per step;
- `scratch0` at completion;
- `0x2240c`, `0x100ce0`, PMC_ENABLE and temperature before and after;
- the VPR state.

Invariants at hand-off:
- `0x2240c` bit 1 = 1;
- VRAM size `S` from `0x100ce0` (nouveau `gp102_fb_vidmem_size`): `S = (bits 9:4) << ((bits 3:0) + 20)`, and if bit 30 is set, `S = S / 16 * 15`. `S` must equal the expected size for the board (GTX 1080 Ti: 11 GiB). **POLICY:** the expected size comes from a per-device-ID table plus a module-parameter override. A mismatch is `VramSizeMismatch` and is fatal: it means bad training;
- the PMU runs PRE_OS, or is halted with a warning recorded;
- VPR state is reported, not fixed: write `0x2` to `0x100cd0`, then `locked = rd32(0x100cd0) & 0x10` (nouveau `gp102_fb_vpr_scrub_required`). The NVDEC scrubber that clears it belongs to #433 / the existing init. **OPEN-9:** if #433 is not merged when we land, the scrub step needs its own clean spec (NVDEC HS boot of a linux-firmware image). It is out of scope here;
- no RM objects, no BAR1/BAR2 page tables and no interrupts are enabled by `pascal_post`.

After this, the existing `boot_maxwell_pascal_pre_gsp` path runs unchanged: firmware pack, ACR on SEC2/PMU, FECS golden context, runtime. It resets the PMU when it loads the LS PMU, which replaces PRE_OS.

## 10. Firmware requirements

| Item | Origin | Read by us? | Needed for cold POST? |
|---|---|---|---|
| PMU DEVINIT ucode (app 0x04) | Board VBIOS, signed by NVIDIA, verified by the falcon | Structure only (table/descriptor fields). Ucode bytes copied verbatim, never inspected | **Yes** |
| PMU PRE_OS ucode (app 0x01) | Board VBIOS | Same | Yes (fan safety) |
| Devinit tables and boot scripts | Board VBIOS (BIT 'I') | Parsed per the public opcode spec (§7) | Yes |
| NVDEC VPR scrubber `nvidia/gp102/nvdec/scrubber.bin` | linux-firmware (redistributable) | No | Next step (#433), not POST |
| `gp10x.fw` pack (ACR, LS PMU/SEC2/FECS/GPCCS, video ucode) | nvdriver's existing firmware pack | **No**, never | **No**. Used only by the existing bring-up after hand-off |

**OPEN-G1 (process decision):** parsing **table structures** of our own card's VBIOS (BIT, Falcon Ucode table, devinit script opcodes per the published spec) during development and in a lab-only test (§17.2) is what nouveau and envytools do. This spec assumes it is allowed. Reading or disassembling falcon ucode bytes stays forbidden. (Decided as stated, §20.)

## 11. Memory training, clocks and a sane boot state

- Memory training (GDDR5X on GP102), PLL setup, boot clocks and voltage are done by the DEVINIT application from the board's own scripts. The host does not train, reclock or set voltage. This matches what system firmware does through the option ROM, which nvdriver already handles (#488, last paragraph).
- The result is the board's boot P-state. Higher clocks are upstream's #476/#530 work, which is out of scope and kept off on the hypervisor.
- nouveau's `gp100_ram_init`, used for GP102 too, also runs rammap-table scripts on the host during FB init. nouveau's own comment says the selection is a guess. **OPEN-10:** whether nvdriver's existing Pascal path needs these for full bandwidth. Default: **not run.** The `Execute` mode in §7 exists so that, if measurements (§17.3 bandwidth check) show a gap, a follow-up spec can enable it behind a flag.
- Sanity checks after POST:
  - VRAM size invariant (§9);
  - **POLICY** VRAM probe (module parameter `post_vram_probe`, on in acceptance runs). It runs after VPR is unlocked, through the PRAMIN window (`0x001700` = target address >> 16, data at BAR0 `0x700000..0x7fffff`):
    - write and read back 3 patterns (`0x00000000`, `0xffffffff`, address-in-data) at 64 positions spread over `[256 KiB, S - 1 MiB)`, avoiding the VGA head and VBIOS tail reservations nouveau keeps (`ramgp102.c`);
    - restore `0x001700`;
    - any mismatch is `VramProbeFailed`.
  - Because it needs VPR unlocked, the probe is invoked by the integration layer after the existing scrub step, not inside `pascal_post`.

## 12. Power and thermal safety

- Until DEVINIT completes, the hardware thermal-shutdown parameters may not be programmed: devinit programs them from a secure context (Falcon-Security). **POLICY:** keep the SBR-to-DEVINIT-done window short (§15), and never enable any engine before step 9.
- Temperature: `T = rd32(0x020460)`. Valid if bit 29 is set. °C = `(T & 0x0001fff8) >> 8` (nouveau `therm/gp100.c`). Before POST the sensor may be invalid; that is not an error.
- Limits (**POLICY**, tunable by module parameter):
  - pre-POST: refuse if valid and ≥ 85 °C;
  - post-POST window of 2 s at 100 ms sampling: fail `Overtemp` if ≥ 90 °C, or if it rises by more than 10 °C in the window;
  - sensor still invalid 500 ms after DEVINIT: warning `NoTempSensor`.
- Fans: PRE_OS keeps them under control until the LS PMU takes over (nouveau comment in `gm200_devinit_preos`). Between the existing init's PMU reset and the LS PMU start, fan control is whatever hardware/devinit left. That window belongs to the existing init.
- Voltage: never touched by the host. INIT_VDT runs inside the PMU. GV100 #457 shows that host-driven PMU voltage paths can wedge a host.
- Failure safe state:
  - **POLICY:** on any failure after step 2, put the PMU in reset (step 2's engine-reset pulse, without a restart) and leave the GPU otherwise untouched;
  - the caller does not register the mdev parent and emits `NV_RS_VGPU=down`;
  - recovery is another SBR. **OPEN-11:** whether a stronger safe state, such as D3hot, is better for an un-POSTed card is not specifiable from public sources.

## 13. Error handling

- One error enum, every variant carrying context. Variants:
  - `AlreadyPosted` (not an error to the caller);
  - `InconsistentPostState`;
  - `RomUnavailable{tried}`, `UnsupportedIfr`, `RomChain`, `RomChecksum`, `DeviceIdMismatch`, `NoBit`, `BitTokenMissing{id}`, `BitTokenVersion{id,ver}`;
  - `NoFalconTable`, `UcodeTableVersion`, `DescVersion`, `NoDevinitApp`, `CompressedUcodeUnsupported`, `OversizedUcode`, `UcodeOutOfImage`;
  - `UnsupportedCore`, `ScriptUnknownOpcode{off,op}`, `ScriptOob{off}`, `ScriptBadTarget{off}`, `ScriptStepLimit`;
  - `TooHot{c}`;
  - `PmuNotEnabled`, `PmuScrubTimeout`, `BadInterface`;
  - `DevinitTimeout{scratch0}`, `DevinitHalted{scratch0}`;
  - `PostFlagNotSet`, `NoVram`, `VramSizeMismatch{got,want}`;
  - `PreOsNotRunning` (warning), `Overtemp{c}`;
  - `VramProbeFailed{addr,want,got}` (integration layer).
- Every variant maps to one distinct bring-up note code and one negative errno. This answers #488's request 1: a cold card is diagnosable without BAR0 reads.
- **No retries inside the module.** DEVINIT is attempted at most once per reset. A retry needs a new SBR, which is the caller's policy. **POLICY:** the host's slice cycle may do up to 2 extra SBR + bind attempts, then marks the GPU down.
- The PROM shadow bit and the PRAMIN window base are restored on every exit path (RAII guard).
- No panics. All arithmetic on table values is checked. Every loop is bounded.

## 14. Idempotence across repeated SBR cycles

- The decision is stateless (§4). It depends only on hardware state, never on a "we already posted" software flag, because an SBR invalidates any such flag.
- Calling `pascal_post` twice without an SBR in between: the second call sees `AlreadyPosted` and does nothing.
- The VBIOS cache is immutable after validation. It is shared read-only by all later binds and is discarded on module unload or when re-validation (§5.4) fails.
- No state is left in PMU DMEM/IMEM that a later cycle relies on. Every cycle reuploads.
- Resource balance: after N cycles, kernel memory (kmemleak), MMIO mappings and ROM enable state equal those after 1 cycle (§17.3).

## 15. Timing budget

| Phase | Budget (deadline) | Basis |
|---|---|---|
| SBR assert + settle (caller) | Assert ≥ 1 ms (Linux uses 2 ms). Then 100 ms before the first config request at ≤ 5 GT/s, or 100 ms after link training at > 5 GT/s. The device may answer with Configuration Request Retry Status for up to 1 s. Deadline 1.2 s | PCIe Base spec (Conventional Reset timing); Linux `pci_bridge_wait_for_secondary_bus` |
| VBIOS from cache + re-validation | ≤ 20 ms | 4 KiB PROM read + SHA-256 of ≤ 1 MiB |
| VBIOS from PROM (first bind only) | ≤ 1.5 s | ≤ 256 Ki 32-bit MMIO reads |
| Parse gate | ≤ 50 ms | Pure CPU |
| PMU reset + scrub | ≤ 20 ms | nouveau 10 ms scrub deadline |
| Upload DEVINIT + tables + scripts | ≤ 50 ms | PIO of < 128 KiB |
| DEVINIT run | **≤ 2000 ms** (nouveau). Typical value **OPEN-12**, measure | nouveau `gm200_devinit_post` |
| PRE_OS start + 50 ms check | ≤ 100 ms | |
| Thermal window | 2 s (overlaps the existing init only if the caller chooses; default sequential) | POLICY |
| **Total `pascal_post`, cached path** | **target ≤ 2.5 s, hard fail at 5 s** | |

The slice cycle's readiness wait (`udevadm wait --timeout`) must budget the SBR, `pascal_post` and the existing bring-up. **POLICY:** 30 s, then revisit with M3 measurements.

## 16. Integration

- Call site: the Maxwell/Pascal pre-GSP entry, before the first `LOCAL_MEMORY_RANGE` read, for chipsets `0x130..0x13f`. The GP102 sequence is the only one this spec covers; the others are gated behind a module parameter until they are field-tested.
- **OPEN-13 (process):** the call site lives in `kernel/adapter_start.rs`, whose body our implementers do not read (README). They may use only its public signatures. Options:
  - (a) we ship `pascal_post` as a clean module plus a public entry function, and an upstream maintainer adds the call per our RFC;
  - (b) our implementer adds the one call guided only by the public function signature and the #488 field report's description of the path. The reviewer checks that no other line changed.
  - A process decision chooses (closed in §20, RE-24).
- Coexistence with upstream #547 (GP104). Our module claims GP102. Making it replace #547 for GP104 is an upstream conversation after M3; it is not in this spec.
- Readiness: `NV_RS_VGPU=ready` ([`mdev-host.md`](mdev-host.md) §3) is emitted only after `pascal_post` succeeds **and** the existing bring-up finishes. A `pascal_post` failure emits `NV_RS_VGPU=down` with the note code.
- Exports: debugfs `pascal_post/report` (last `PostReport`) and `pascal_post/trace` (§7 Trace of the boot scripts). Neither exposes ucode bytes.

## 17. Testing

### 17.1 Unit tests (host, `cargo test`, no hardware)

All fixtures are **synthetic images we build ourselves** with a small test-only builder (ROM header, PCIR, NPDE, IFR v1/v2/v3, BIT, tokens, Falcon Ucode table, descriptors, scripts). No NVIDIA ROMs are committed.

- **Image parser:**
  - IFR v1/v2/v3 and none;
  - bad signature, bad directory, misaligned offset, offset ≥ 1 MiB;
  - chain with PCIR/NPDE, last flags, type 0x70;
  - checksum pass/fail per source policy;
  - pointer adjustment with and without an `0xE0` image (nouveau form = BIT-spec form);
  - device-ID mismatch.
- **BIT:** header-size field honoured; token lookup; null pointer = absent; version/size gates for 'I', 'p', 'i', 'M'.
- **Falcon Ucode table:**
  - v1 parse, first-match selection, missing app;
  - desc_size ≠ 0x30;
  - stored ≠ uncompressed;
  - every derived section in and out of bounds;
  - size not a multiple of 4.
- **Script engine:**
  - one test per opcode in §7.3 (length, operand decode, condition-flag class);
  - NOT/RESUME/DONE/DONE_CONDITION;
  - REPEAT/END_REPEAT incl. nesting limit;
  - SUB/SUB_DIRECT saving and restoring `C` (PMU semantics);
  - JUMP/JUMP_DIRECT/JUMP_REL incl. negative displacement;
  - unknown opcode; core88-only opcode at core86;
  - step limit; OOB operand; bad target;
  - `XMEMSEL` arrays with strap counts 1..16;
  - 0xaf reiterate shapes;
  - `Parse` visits both branches;
  - `Execute` with allowlist: writes outside it are refused, PMU-only opcodes are refused.
- **Sequencer** against a fake device (`RegIo` model of PMU ports with IMEM/DMEM arrays, secure tags, scrub bits, SCRATCH0 completion after K polls, temperature register, `0x2240c`/`0x100ce0`/`0x100cd0`):
  - golden write log for a synthetic image: exact register order, values and padding;
  - DMEM argument resolution;
  - every error path (scrub stuck, timeout, halted, flag not set, no VRAM, size mismatch, too hot, PRE_OS absent or not running);
  - guards restore `0x088050`/`0x001700` on every path;
  - second call without reset gives `AlreadyPosted`.
- **Property and fuzz tests** (repo style, `rmapi/fuzz_tests.rs`). For random images and random script bytes:
  - the parser never panics and always terminates within the step limit;
  - it never reads outside the buffer;
  - the sequencer never writes a PMU port before the parse gate passed.
- **Timing:** a fake clock checks every deadline in §15 and that polling intervals are ≥ 1 ms.

### 17.2 Lab-only VBIOS conformance (needs OPEN-G1 approval)

- A test, skipped by default, reads our card's ROM (`/sys/bus/pci/devices/<bdf>/rom`, or PROM through the driver's debugfs) on our lab host. It runs only the §5-§7 pure parsers in `Parse` mode and records:
  - BIT tokens and versions;
  - app IDs and descriptor sizes;
  - core level;
  - the opcode histogram;
  - zero unknown opcodes.
- This closes OPEN-2, OPEN-3, OPEN-4 and OPEN-6. Output is metadata only. The ROM file itself is never committed or shared.

### 17.3 Hardware acceptance on our lab host

- The test runs with the stock NVIDIA modules blacklisted for the duration. nvdriver's guide says never to reset a GPU via sysfs on a host where stock `nvidia.ko` may be reloaded.
- The rollback plan is one final SBR and a rebind of the previous configuration, or a power cycle.

0. **Baseline probe (read-only):**
   - record `0x2240c`, `0x100ce0`, `0x000200`, `0x020460`;
   - SBR via `reset_subordinate` on the upstream bridge;
   - record the same registers again. This closes OPEN-1.
1. **Single cold POST** with full trace and report. Check the §9 invariants, the bandwidth sample (step 3) and the thermal window.
2. **100-cycle soak**, no power cycle. Each cycle:
   1. SBR;
   2. bind `nvidia_rs` with runtime engines;
   3. `pascal_post`, then the existing init (incl. VPR scrub) to ready;
   4. VRAM probe;
   5. smoke test: `nvidia-smi -L`, CUDA vector add + 1 GiB memcpy H2D/D2H with checksum, the pre-Volta parity subset once #744 is available;
   6. unbind.
3. **Pass criteria:**
   - 100/100 cycles reach ready;
   - 0 `pascal_post` errors, 0 Xid;
   - no host hang, no AER uncorrectable errors;
   - `pascal_post` p50/p99 times inside §15;
   - peak temperature < 85 °C;
   - VRAM size identical every cycle;
   - kmemleak clean;
   - D2H/H2D bandwidth within 10% of cycle 1 (detects partial training).
   - Logs: one JSON `PostReport` per cycle, archived with the run.
4. **Negative tests:**
   - bind on an already-POSTed card gives `AlreadyPosted`, and the existing init still works;
   - fault-injection parameters: corrupt cached image (expect a re-read from PROM), forced DEVINIT timeout (expect `DevinitTimeout`, PMU left in reset, the next SBR cycle recovers), PRE_OS skipped (expect a warning, and the bring-up completes);
   - unbind mid-POST is refused or waited for (no torn state).
5. **One host cold boot** (power-on without option-ROM execution, matching #488): the first bind POSTs successfully.
6. **Restore** the previous configuration and confirm that the host's slice cycle still passes its contract tests.

## 18. OPEN items

| ID | Item | How it closes |
|---|---|---|
| OPEN-1 | Does SBR clear `0x2240c` bit 1 / `0x100ce0` on GP102? | §17.3 step 0 (read-only probe) |
| OPEN-2 | Pascal = devinit `core86` mapping (inferred from VBIOS major `0x86`) | §17.2 BIT 'i' read |
| OPEN-3 | Meaning of opcode 0x5a on core86 (official POLL_I2C vs envytools/nouveau ZM_REG_INDIRECT; length 7 either way) | §17.2 histogram; matters only for `Execute` |
| OPEN-4 | Falcon Ucode table / descriptor versions and compression on GP102 VBIOSes | §17.2 |
| OPEN-5 | Public, verifiable source for the PMU IMEM/DMEM size (HWCFG) on GP102 | Search envytools/open-gpu-doc further; until then fixed 64 KiB policy bounds |
| OPEN-6 | Whether the non-GC6 boot-scripts segment (BIT 'I' `+0x1e/+0x20`) must also be uploaded for a full cold POST | §17.2 shows whether it is non-empty; §17.3 shows whether POST is complete without it |
| OPEN-7 | Whether PMC_ENABLE bit 13 (PMU) can ever be clear after SBR, and the correct action | §17.3 step 0 |
| OPEN-8 | Meaning of SCRATCH0 bits other than 13 after DEVINIT (error codes) | Not public. Log the raw value |
| OPEN-9 | VPR scrub ownership if #433 is not merged (needs its own clean spec: NVDEC HS boot of a linux-firmware image) | Track #433 |
| OPEN-10 | Whether host-run rammap scripts (nouveau `gp100_ram_init`) are needed for full memory performance | §17.3 bandwidth criterion; follow-up spec if a gap is found |
| OPEN-11 | Best safe state for a card whose POST failed (PMU-in-reset vs D3hot) | Not public. Policy is PMU-in-reset + SBR |
| OPEN-12 | Typical DEVINIT duration on GP102 | §17.3 measurements |
| OPEN-13 | How the call site gets into `adapter_start.rs`, whose body we do not read | Process decision (§16) |
| OPEN-G1 | Confirm that parsing our card's VBIOS **table structures** (not ucode bytes) in development and lab tests is allowed | Process decision |

## 19. Sources read (all public)

- **NVIDIA open-gpu-doc** (MIT), `github.com/NVIDIA/open-gpu-doc` @ `9fdf5c4`:
  - `Devinit/devinit.xml` (normative opcode spec);
  - `BIOS-Information-Table/BIOS-Information-Table.html`;
  - `Falcon-Security/Falcon-Security.html`.
- **Linux** (`torvalds/linux` @ `292ac9b`, 2026-12-06), nouveau (MIT):
  - `nvkm/subdev/devinit/{base,gm200,gm107,gf100,nv50,priv.h}`, `nv04.c` (post/preinit only);
  - `nvkm/subdev/bios/{base,bit,pmu,init,shadow,shadowrom,shadowramin,shadowacpi,shadowpci,image,pcir,npde,ramcfg,rammap}.c` and `include/nvkm/subdev/bios/pmu.h`;
  - `nvkm/subdev/fb/{gp102,ramgp100,ramgp102,base}.c`;
  - `nvkm/subdev/pmu/{gp102,gm200}.c`;
  - `nvkm/falcon/{gm200,gp102,base,v1}.c` (reset/start parts);
  - `nvkm/subdev/pci/{base,gp100,gf100}.c` (config-mirror base);
  - `nvkm/subdev/mc/{gk104,gf100}.c` (reset tables);
  - `nvkm/subdev/therm/gp100.c`;
  - `nvkm/engine/device/base.c` (GP102 chip table, preinit order).
- nova-core docs (GPL-2.0 / MIT, documentation only): `Documentation/gpu/nova/core/{devinit,falcon,vbios}.rst`.
- **envytools** (MIT), `envytools/envytools` @ `f102b82`:
  - `nvbios/p.c`, `nvbios/bios.h` (app IDs), `nvbios/nvbios.c` (opcode decode for 0x5a, 0x92, 0x9e, 0xaa-0xb6);
  - `docs/hw/falcon/{io,proc}.rst`.
- **PCI Express Base Specification:** Conventional Reset and Secondary Bus Reset timing (from general knowledge of the spec; the reviewer should cite the exact section number).
- **nvdriver** @ `3ab7efc6`:
  - issue #488 body only (black-box field report; it names closed symbols but contains no code);
  - PR #547/#693 titles and merge status only;
  - public signatures only of `src/gpu/vbios_devinit.rs`, `kernel/devinit_bringup.rs`, `src/gpu/pmu_post_init.rs`, `src/gpu/base_post_load.rs`;
  - `docs/GPU_BRINGUP_GUIDE.md` §1 and §5;
  - `docs/pascal-validation-2026-12-03/README.md` lines 60-130;
  - module doc headers and `pub` lines of `src/gpu/rom_{source,prom,acpi,acquire}.rs` and `kernel/rom{,_acquire,_cache,_source}.rs`;
  - grep of `kernel-open/nvidia/pci_driver.c`.
- Our design overview ([`README.md`](README.md)).

## 20. Review edits (third-party clean-room review, 2026-12-06; normative, supersede §0-§19)

Each edit names the section it changes, the new rule and its public source. "nouveau" means Linux `drivers/gpu/drm/nouveau/`.

### Provenance and attribution

- **RE-1 (§2 row 4).** Replace "They exist only in an engine running at PL3" with: "DOWNGRADE lowers the privilege level of the EXT transaction to 0; RESTORE returns it to 3. Per the audits, only the PMU Devinit Engine implements them; the VGA BIOS, RM and FCode engines do not." (`devinit.xml` opcodes 0xAD/0xAE, `<details>` and `<audit>`.) The same audits show that 0xab, 0xac, 0xaf and 0xb3 are implemented only by the PMU engine.
- **RE-2 (§5.3).** The checksum rule is **POLICY**, stricter than nouveau. In nouveau only ACPI has `require_checksum`. PROM and PCI failures only lower the source score (nouveau `nvkm/subdev/bios/shadow.c` `shadow_image`, `shadowacpi.c`). Keep the rule: a type-0x00 checksum failure is `RomChecksum` for PROM, ACPI and cache.
- **RE-3 (§4).** The "Ambiguous" and "Inconsistent" rows use `0x100ce0` as a second indicator. That is **POLICY**, based on the #488 black-box report. nouveau's own fallback for VBIOSes that do not set bit 1 is the VGA CRTC test (CR00/CR1A non-zero means posted; nouveau `devinit/gf100.c` `gf100_devinit_preinit`). That test is not required here: after an SBR the CRTC state is reset, and the register path is not in our verified sources.
- **RE-4 (§8 register table, §15, §19).**
  - Rename `0x10c` to "UC_BLOCK_ON_FIFO (nouveau uses bits 1-2 as IMEM/DMEM scrub busy and writes 0 before start)". Rename `0x048` to "FIFO_ENABLE (nouveau clears bits 1:0 on disable)". Source for the names: envytools `docs/hw/falcon/io.rst`. The behaviour stays as cited.
  - §15 SBR row and §19 PCIe line: cite PCIe Base Spec r6.0 §6.6.1 (Conventional Reset: device ready within 1 s, 100 ms rules) and §2.3.1 (Request Retry Status can extend that), as quoted in Linux `drivers/pci/pci.c` (`PCI_RESET_WAIT` = 1000 ms, `PCIE_RESET_READY_POLL_MS` = 60000 ms, `pci_bridge_wait_for_secondary_bus`, `pci_reset_secondary_bus` 2 ms assert).
  - The settle wait belongs to the kernel's reset path, not to us. Delete the 1.2 s deadline. `pascal_post` budgets start at bind.

### Register sequences

- **RE-5 (§8 step 2.3).** Replace "write `0` to `F+0x040`" with "read `F+0x040` and write the same value back (a touch, not a clear)". Source: nouveau `falcon/gm200.c` `gm200_flcn_reset_wait_mem_scrubbing` calls `nvkm_falcon_mask(falcon, 0x040, 0, 0)`. `nvkm_mask` reads `v`, then writes `(v & ~mask) | data` (`include/nvkm/core/device.h`).
- **RE-6 (§8 step 2, full PMU reset).** Replace steps 2.1-2.4 with the exact nouveau sequence. `nvkm_falcon_reset` = `gm200_flcn_disable` then `gm200_flcn_enable`. The GP102 PMU has no `select` and no `reset_pmc` (nouveau `falcon/base.c`, `falcon/gm200.c`, `falcon/gp102.c`, `pmu/gp102.c`). "RMW" below means read, change only the named bits, write back.
  1. RMW `F+0x048`: clear bits 1:0.
  2. Write `0xffffffff` to `F+0x014`.
  3. Engine reset A:
     1. RMW `F+0x3c0`: set bit 0.
     2. Wait 10 µs.
     3. RMW `F+0x3c0`: clear bit 0.
     4. Touch `F+0x040` (RE-5).
     5. Poll `F+0x10c & 0x6 == 0`, 10 ms deadline (`PmuScrubTimeout`).
  4. Engine reset B: repeat step 3 exactly.
  5. Scrub wait: touch `F+0x040`, then poll `F+0x10c & 0x6 == 0`, 10 ms deadline.
  6. Write `rd32(0x000000)` to `F+0x084`.
  - The PMC_ENABLE bit 13 check (`PmuNotEnabled`) stays. It is read-only and is done before step 1.
  - The §17.1 golden write log must reproduce this order exactly.
  - The §12 failure safe state is "engine reset A, without the restart". Afterwards the falcon is STOPPED (envytools `docs/hw/falcon/proc.rst`, state table: "any → STOPPED: Reset").
- **RE-7 (§8 step 10, PRE_OS start).** For PRE_OS, run step 2 (RE-6), step 3, step 4, then **only 7.2-7.4**: BOOTVEC, then `0` to UC_BLOCK_ON_FIFO, then CPUCTL/alias start. Do **not** write `0x00005000` to SCRATCH0 for PRE_OS. Source: nouveau `devinit/gm200.c`, where `pmu_load(…, 0x01, …)` calls `pmu_exec` only. The `0x5000` write exists only in `gm200_devinit_post`.
- **RE-7a (§8 step 5).** DMEM argument reads write DMEMC with the **bare** address, with bits 24 and 25 clear: one write, then one read per word (nouveau `pmu_args`; envytools `isa.rst` "This only works for a single word").
- **RE-7b (§8 step 7.4).** Using the `0x130` alias when CPUCTL bit 6 is set comes from `nvkm_falcon_v1_start`. nouveau's devinit path writes `0x100` directly. Keep the alias rule as **POLICY**, and record which register was used in `PostReport`.

### Data structures and parsing

- **RE-8 (§7.1 Parse entry points).** Replace "walks the boot-scripts blob and every script reachable from the script table" with:
  - **Script table:** at BIT 'I' `+0x00`, an array of u16 script pointers. It ends at the first `0x0000` entry (nouveau `bios/init.c` `init_script`, `nvbios_post`). **POLICY:** at most 256 entries; no terminator by then is `ScriptTableUnterminated`.
  - **Entry points:** every script-table entry, plus the 'I' `+0x0e` private boot script and the `+0x12` PCIe settings script when non-null.
  - **Edges:** `INIT_SUB`/`INIT_JUMP` by script index (index must be below the table length, else `ScriptBadTarget`), `INIT_SUB_DIRECT`/`INIT_JUMP_DIRECT` (absolute u16), `INIT_JUMP_REL`.
  - **Coverage (not a gate):** record, per blob (boot scripts `+0x18/+0x1a`, non-GC6 `+0x1e/+0x20`), the fraction of its bytes covered by visited opcodes, and whether every entry point lies inside the boot-scripts blob. Both go in `PostReport` and the §17.2 output. Whether entry points must lie in the blob is a lab fact (§17.2), not a gate.
  - **Gate:** every visited opcode is known at the core level, every operand is in bounds, every target is valid, and every limit holds.
- **RE-9 (§7.2 addresses).** Script-table pointers, `SUB_DIRECT`/`JUMP_DIRECT` targets and every table pointer inside scripts are raw ROM pointers. Resolve them with §5.4 before every read, as nouveau does (all `nvbios_rd*` go through `nvbios_addr`, `bios/base.c`). `JUMP_REL` is relative to the resolved offset.
- **RE-10 (§5.5 'M' row).** The strap count is the byte at 'M' `+2` when the version is 1 and the size is ≥ 5. It is the byte at `+0` when the version is 2 and the size is ≥ 3 (nouveau `bios/ramcfg.c` `nvbios_ramcfg_count`). **POLICY:** a missing 'M' or a count outside 1..16 is not an error by itself. It becomes `BadStrapCount` when Parse reaches 0x87 or 0x8f.
- **RE-10a (§5.5 'I' row).** Read the non-GC6 pair (`+0x1e`/`+0x20`) only if the 'I' size is ≥ 0x22 (BIT spec BIT_NVINIT_PTRS has 17 u16 fields). Otherwise record it as absent. The size ≥ 0x1c gate for POST stays (nouveau `gm200_devinit_post`).
- **RE-10b (§5.4).** Validate the BIT header checksum: the byte sum of `header_size` bytes from the start of the BIT header must be 0 mod 256 (BIT spec, "HeaderChecksum"). On mismatch, return `NoBit`. **POLICY:** 'i' needs only a size ≥ 5 for the patch byte. The version is not checked (nouveau `nvkm_bios_new` checks the size only).
- **RE-10c (§5.3).** A type-0x70 image ends the chain (nouveau `image.c` sets `last = true`).
- **RE-11 (§5.4, §5.6, §6, straddling).** nouveau resolves every read separately. A range that crosses `image0_size` would therefore be split across two places. **POLICY:** every resolved range must lie entirely on one side of `image0_size`, either `[p, p+len) ⊂ [0, image0_size)` or `p ≥ image0_size`; otherwise `RomStraddle`. This covers:
  - the Falcon Ucode table;
  - each descriptor plus its image;
  - each of the three ucode sections;
  - the two 'I' blobs;
  - each script.

  Once that holds, adjusting the base once is the same as nouveau's per-read adjustment.
- **RE-12 (§5.6 descriptor validation, add).**
  - Entry target ID must be `0x01` (PMU; envytools `nvbios/bios.h` `ENVY_BIOS_FALCON_UCODE_TARGET_ID_PMU`). Skip entries with any other target.
  - Require `imem_virt_base ≤ imem_sec_base`, else `UcodeLayout`.
  - `boot_pmu`, `boot_size` and therefore `sec_pmu` must be multiples of 256, else `UcodeLayout`. IMEM is written in 256-byte pages (envytools `isa.rst` "Code segment" and the upload text: "Writing code segment can only be done in aligned page units"). nouveau's padding (`pmu_code`) assumes this.
  - Record `imem_virt_base`. When it is ≠ 0, warn `DescLayoutAmbiguous`: envytools (`p.c` dump) takes the boot section as `imem_sec_base` bytes, nouveau as `imem_sec_base - imem_virt_base`. We follow nouveau (OPEN-15).
  - Record whether `boot_size + sec_size == imem_load_size` (warn on mismatch; neither source uses `imem_load_size`).
  - Capacity: `align256(sec_pmu + sec_size) ≤ IMEM`, `data_pmu + data_size ≤ DMEM`, and both argument destinations plus their lengths ≤ DMEM.
- **RE-13 (§5.6, OPEN-5 closed).** Read IMEM/DMEM sizes from `F+0x108` after the PMU reset:
  - IMEM = `(r & 0x1ff) << 8`;
  - DMEM = `(r & 0x3fe00) >> 1` (bits 9-17, shifted left by 8).

  Sources: nouveau `falcon/base.c` (`code.limit`, `data.limit`); envytools `isa.rst` "Code segment" and `data.rst`. A zero or all-ones read is `PmuNotEnabled`. Keep 64 KiB each as a **POLICY** upper sanity cap.
- **RE-22 (§7.3 table corrections; source `devinit.xml` layouts, recomputed).**
  - `0x10-0x1e`: lengths are fixed. Stream data comes from the separate 256-byte data buffer, not from the script ("Data Buffer and Stream Capability", "Data Buffer Selection"). Lengths: 0x10 = 9, 0x11 = 5, 0x12 = 5, 0x13 = 5, 0x14 = 3, 0x15 = 5, 0x16 = 2, 0x18 = 2, 0x19 = 2, 0x1a = 4, 0x1b = 3, 0x1c = 2 (its XML size of "-8" is one byte), 0x1d = 3, 0x1e = 5. 0x17 is not defined.
  - `0x20-0x2e`: 0x20 = 10, 0x21 = 6, 0x22 = 6, 0x23 = 6, 0x24 = 4, 0x25 = 6, 0x26 = 3, 0x28 = 3, 0x29 = 3, 0x2c = 6, 0x2d = 3, 0x2e = 6.
  - `0x7b-0x82`: 0x7b/0x7c/0x7d = 6, 0x7e = 3, 0x7f/0x80/0x81 = 3, **0x82 = 1**.
  - `0x3a`: length 3 when the condition ID is in {0x00, 0x01, 0x02, 0x05, 0x06, 0x07, 0xFF}; otherwise 3 + `condition_length` (the byte at +2). Topic text of 0x3A; nouveau `init_generic_condition`. Note that the XML class `ignores` contradicts its own text ("condition flag set to skip if not met"); `Execute` follows the text.
  - Discrepancy table, add a row for 0xaf: the `devinit.xml` layout shows an array of (addr, data) pairs. envytools (`nvbios.c` case 0xaf) reads `reiterate` at +1, `count` at +2, then `count` addresses, then `reiterate × count` data words. Use envytools. The two forms agree when reiterate = 1. The §17.2 coverage check confirms it.
  - The 0x6d/0x73 rows mean: not in the core86 set, so `ScriptUnknownOpcode`. Their lengths are irrelevant.
- **RE-23 (§13 error enum additions and errno map).**
  - New variants:
    - `ScriptTableUnterminated`;
    - `BadStrapCount{op}`;
    - `RomStraddle{what}`;
    - `UcodeLayout{what}`;
    - `DescLayoutAmbiguous` (warning);
    - `VramProbeSkipped` (note, integration layer).
  - Errno map (**POLICY**):

    | Variants | errno |
    |---|---|
    | `AlreadyPosted` | 0 |
    | `RomUnavailable` | `-ENODEV` |
    | ROM, BIT, table, descriptor, layout and script errors | `-ENOEXEC` |
    | `UnsupportedIfr`, `UnsupportedCore`, `CompressedUcodeUnsupported` | `-EOPNOTSUPP` |
    | `PmuScrubTimeout`, `DevinitTimeout` | `-ETIMEDOUT` |
    | `TooHot` | `-EAGAIN` |
    | `InconsistentPostState`, `PmuNotEnabled`, `BadInterface`, `DevinitHalted`, `PostFlagNotSet`, `NoVram`, `VramSizeMismatch`, `Overtemp`, `VramProbeFailed` | `-EIO` |

  - The note code is the stable enum discriminant. It is listed in a table in the module doc and never reused.

### Safety

- **RE-14 (§8 steps 8 and 10, HS visibility).** DEVINIT and PRE_OS run with a secure IMEM section. `Falcon-Security` says an HS falcon's registers "cannot be read or written from outside". So:
  - the Halted/Timeout split (step 8) and `PreOsNotRunning` (step 10) are **diagnostic only** and never change control flow;
  - CPUCTL is logged raw;
  - control flow depends only on the SCRATCH0 completion bit (host-readable in practice, since nouveau polls it) and on the §9 invariants.

  New item OPEN-14.
- **RE-15 (§11 VRAM probe).**
  - Each probed word is read and saved first, then the patterns are written and checked, then the original is restored.
  - The probe may run only while no engine or falcon other than the PMU is running: after the VPR scrub and before ACR/LS falcon boot.
  - If the integration layer has no such point (it must not read implementation bodies to find one), the probe runs inside `pascal_post` when VPR reports unlocked. If VPR is locked, it is skipped with `VramProbeSkipped`.
  - PRAMIN: write `0x001700 = (addr >> 16) & 0xffffff` with TARGET bits 25:24 = 0 (VRAM), 64 KiB-aligned bases (nova-core `Documentation/gpu/nova/core/pramin.rst`). Restore the previous `0x001700` value.
- **RE-16 (§12, §17.3 thermal).**
  - The integration layer and the acceptance harness sample `0x020460` at 1 Hz for the whole cycle, from bind to unbind.
  - At ≥ 88 °C (**POLICY**), abort the run, unbind, SBR and stop the soak.
  - Acceptance pass criteria add: 0 `PreOsNotRunning` and 0 `NoPreOs` (fan control is PRE_OS until the LS PMU starts; nouveau comment in `gm200_devinit_preos`).
- **RE-17 (§8 preconditions, add).**
  - The device is in D0, PCI_COMMAND memory space is enabled, and BAR0 is mapped.
  - No other function of the same device (the HDMI audio function `.1`) is bound to a driver that accesses it during `pascal_post`.
  - `pascal_post` checks D0 and memory decoding through the PCI core and fails `RomUnavailable{tried: []}` otherwise.

### Testing and acceptance

- **RE-18 (§17.1, add).**
  - Golden write-log tests for RE-5, RE-6, RE-7 and RE-7a.
  - Tests for:
    - script-table termination at 0x0000 and at the 256-entry bound;
    - JUMP/SUB index out of the table;
    - 'M' v1/v2 strap offsets and an out-of-range count reached via 0x87/0x8f;
    - `GENERIC_CONDITION` with known and unknown IDs;
    - `RomStraddle` for each range kind;
    - `UcodeLayout` (unaligned `boot_pmu`, `boot_size`, `virt_base > sec_base`);
    - `F+0x108` decode;
    - BIT header checksum;
    - target-ID skip.
  - The fake device returns arbitrary CPUCTL values while the "HS window" is active. The sequencer outcome must not change (RE-14).
  - VRAM-probe save/restore leaves the fake VRAM unchanged.
- **RE-19 (§17.3 leak criterion).** Use kmemleak only if the CI-built test kernel enables `CONFIG_DEBUG_KMEMLEAK`. Otherwise: `/proc/slabinfo` totals, and `Slab`/`SUnreclaim` from `/proc/meminfo`, after cycle 100 are within 1% of cycle 1, and module allocation counters are equal.
- **RE-20 (§17.3 each cycle).** Before the SBR, unbind both functions of the GPU (`.0` and the HDMI audio `.1`) or hold `.1` on `vfio-pci`. Writing 1 to `reset_subordinate` resets every device below the bridge (Linux `Documentation/ABI/testing/sysfs-bus-pci`).
- **RE-21 (§17.3 pass criteria split).**
  - **M3 gate (POST):**
    - §9 invariants;
    - VRAM probe (or `VramProbeSkipped` with a reason);
    - existing init reaches ready;
    - `nvidia-smi -L`;
    - thermal (RE-16);
    - leak (RE-19);
    - timing.
  - **M3+M1 gate:** CUDA vector add, 1 GiB H2D/D2H checksum, bandwidth within 10% of cycle 1, the parity subset. These need the GP102 context fixes from the upstream PR stack (#406/#424). OPEN-10 closes only at this gate.
  - Timing (§15): cached-path hard fail 5 s; first bind (PROM read) hard fail 7 s.

### Process

- **RE-24 (§16, OPEN-13 closed 2026-12-06: option b).**
  - Our implementer adds the call as the **first statement** of the Maxwell/Pascal pre-GSP entry function, gated on chipset `0x132`.
  - To find it, the implementer may use only `grep -n` for the function's `fn` line in `kernel/adapter_start.rs` and read that signature line. It must not read the body, the comments or any neighbouring line.
  - If the signature does not provide BAR0 access in a form `pascal_post` can take, the implementer stops and files that as a question. It must not read further.
  - The reviewer checks that the diff to that file is the call line plus at most a `use` line.
  - The implementer does not read the bodies of `src/gpu/rom_*.rs` or `kernel/rom*.rs` either.

### OPEN items (replaces §18 status)

- **Closed:**
  - OPEN-G1 (decided 2026-12-06: VBIOS table structures allowed, ucode bytes never);
  - OPEN-13 (RE-24);
  - OPEN-5 (RE-13).
- **Closable now by the §17.2 lab parse** (allowed under G1):
  - OPEN-2, OPEN-3, OPEN-4;
  - new OPEN-15 (`imem_virt_base` value; RE-12);
  - the "present and non-empty" half of OPEN-6.
- **Need a hardware probe on our lab host:**
  - OPEN-1 and OPEN-7 (§17.3 step 0);
  - OPEN-12;
  - new OPEN-14 (what CPUCTL reads return while HS DEVINIT/PRE_OS runs; §17.3 step 1 trace);
  - the "POST complete without the non-GC6 segment" half of OPEN-6;
  - OPEN-10 (also needs M1).
- **Stay open by nature:**
  - OPEN-8 (not public; log raw);
  - OPEN-9 (track #433);
  - OPEN-11 (policy: PMU in reset + SBR).
