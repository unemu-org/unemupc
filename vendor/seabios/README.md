# SeaBIOS and SeaVGABIOS 1.17.0 ISA firmware fixtures

[`fetch.sh`](fetch.sh) builds `bios-1.17.0-isa.bin` from
[unemu-org/seabios](https://github.com/unemu-org/seabios), pinned at release
**v1.17.0-unemu6**, commit
`13dac8ec61fb16dc41cdc348d476ecf6639c4ff5`. The fork is the source of truth:
upstream **rel-1.17.0** (`b52ca86e`) plus the documented fix set in
[`README.unemu.md`](https://github.com/unemu-org/seabios/blob/13dac8ec61fb16dc41cdc348d476ecf6639c4ff5/README.unemu.md).
Its initial code fix (`d98685dd`) replaces `__swab32`'s inline `bswapl` with
C that compiles for `-march=i386`. BSWAP requires a 486, and upstream reaches
it through fw_cfg, ATA and block commands. The second fix probes the math
coprocessor before setting the BDA equipment flag and enabling IRQ13, so a
386 without an FPU reports its actual hardware. The third fix (`971ddcf8`)
makes SeaVGABIOS's Bochs VBE setup drop the modes whose depth the DISPI
interface refuses; see [4 bpp planar modes](#bochs-vbe-rom). The fourth fix
(`9a1a1e39`) stops the serial console's receive loop, which the timer
interrupt runs, when the line status register reads FFh, and bounds it to
one 16-byte receive buffer per call: a port that reads FFh (no UART, or one
a protected-mode OS keeps from a DOS virtual machine) reported data ready
forever and hung Windows 95's MS-DOS Prompt. The fifth fix (`49a62bf3`)
makes SeaVGABIOS trust the standard video mode byte of the BIOS data area
(0449h) over the mode it saved in its own BIOS data area fields when the
two disagree: Windows 95 keeps only the standard byte per DOS virtual
machine, so a windowed MS-DOS Prompt in text mode was drawn as the
desktop's VBE mode, into the desktop's framebuffer. Fixes are submitted upstream
(`upc-o0j.23`); there are no source patches applied by this build recipe.
Only this README, the build script and our [`config`](config),
[`vgaconfig`](vgaconfig) and [`vgaconfig-bochs`](vgaconfig-bochs) fragments
are committed.
The clone (`src/`), temporary exports and release source archive (`build/`),
and ROM are gitignored. The release includes LGPLv3-noticed rebuild files in
`unemu/` and README updates. The maintainer once replaced the earlier release
and tag under the same `v1.17.0-unemu1` name to include the first two fixes;
there were no external users yet. Release `v1.17.0-unemu2` adds the third fix
and the Bochs VBE ROM to the release recipe; the Bochs VBE ROM's bytes changed
and it is catalogued as `seavgabios-1.17.0-unemu2-bochs`. Release
`v1.17.0-unemu3` adds the fourth fix and changes only the system BIOS bytes:
the standard-VGA ROM kept `seavgabios-1.17.0-unemu1-stdvga` and the Bochs
VBE ROM kept `seavgabios-1.17.0-unemu2-bochs`. Release `v1.17.0-unemu4` adds
the fifth fix and changes both SeaVGABIOS ROMs, catalogued as
`seavgabios-1.17.0-unemu4-stdvga` and `seavgabios-1.17.0-unemu4-bochs`; the
system BIOS keeps its bytes and `seabios-1.17.0-unemu3-isa`.

Release `v1.17.0-unemu5` changes only the system BIOS: when no supported
PCI bridge is found, it identifies the generic ISA boards' shadow RAM
control at 51Ch–51Fh and locks the option ROMs and F0000h–FFFFFh after
POST. Reboot unlocks the shadow before restoring the pristine BIOS. Both
SeaVGABIOS ROMs keep their `v1.17.0-unemu4` bytes and catalogue IDs.

Release `v1.17.0-unemu6` guards the BIOS extra stack while a suspended
handler owns it. Nested interrupt entries stay on the caller's stack,
`stack_hop_back` preserves a valid caller anchor, and resume uses its own
512-byte stack. POST, INT 18h, INT 19h and resume reset the ownership state.
This prevents a nested BIOS call from overwriting a DOS VM's suspended
INT 08h handler under Windows 95. Both SeaVGABIOS ROMs remain unchanged.

The catalogue identifies this image as `seabios-1.17.0-unemu6-isa`, separating
its bytes and provenance from the original upstream fixture. The output
filename and version suffix stay unchanged. The board is `generic-386-isa`
(`machines/generic-386-seabios.toml`); existing 286 machines do not use it.
CI builds all three ROMs in the fixtures lane. Execution qualification is recorded below.

## Execution boundary (historical, CPU pin `deae5bac`)

This section records the former stop. The current pin passes it; see the end
of this section.

**MEASURED on 2026-11-24, CPU pin `deae5bac`:** the shipped diskless machine
passes fw_cfg, reports 16 MiB RAM from CMOS, relocates init, detects no PCI
system and selects COM1 as its primary display. Port 402h ends with
`Turning on vga text mode console`; COM1 contains only the 11-byte terminal
initialization `\x1bc\x1b[?7l\x1b[2J`.

The first `F3 90` (`REP NOP` / `PAUSE`) is reached in big real mode, CPL 0,
at `F000:A72C` (linear `000FA72Ch`), after **1,117,388 retired instructions**
(**1,147,195 completed steps**, including REP iterations). One more bounded
step records `DeliveryKind::Fault`, vector 6, without an error code, and
leaves CS:IP unchanged. At the 10,000,000-step bound, the machine returns
`RetiredCapReached`, with **9,970,193 retired instructions**, still at that
address; #UD deliveries repeat between working IRQ0 timer interrupts.
A 20,000,000-step diagnostic also remained there.

**READ:** fork `src/stacks.c:607–621` (`check_irqs`) emits
`sti; nop; rep; nop; cli; cld`; `src/x86.h:47–49` uses the same REP NOP
encoding in `cpu_relax`. Intel SDM Volume 2B, **PAUSE — Spin Loop Hint**,
specifies NOP behaviour on earlier IA-32 processors, backward compatible
with all IA-32 processors; see the [Intel instruction reference](https://cdrdv2-public.intel.com/835757/325383-sdm-vol-2abcd.pdf).
This was a CPU decoding boundary, not a firmware minimum-CPU violation.
x86jit b7c10b6f executes F3 90 as NOP on every model; no board or firmware
workaround is applied.

The SeaBIOS probes are normal tests: diskless POST to `No bootable device.`,
INT 15h AH=88h/E801h/E820h against the E820 map, and keyboard reset/resume
after complete POST pass. No guest OS boot is qualified; the entry stays
Listed.

## Build and tools

From the repository root:

```sh
nix develop .#firmware --command bash vendor/seabios/fetch.sh
```

The separate firmware devShell supplies the i686-elf cross GCC and GNU
binutils, Python 3, GNU make, git, tar, coreutils (`sha256sum`), grep and awk.
Kconfig also needs a **native C compiler**: the shell supplies `HOSTCC` from
its native stdenv, while `CROSS_PREFIX` selects the firmware toolchain.
The script passes both on make's command line because SeaBIOS's Makefile
sets `HOSTCC := $(CC)` internally. It also selects cross `cpp` and
`PYTHON=python3`. Equivalent tools outside Nix can use `CROSS_PREFIX` and
`HOSTCC` environment overrides. The default Rust devShell is unchanged.
**IASL is not required**: ACPI table generation and loading are disabled.

The first build clones the fork URL into `src/`; a cached clone containing
the pinned commit rebuilds without network. The script never checks out or
modifies a cached working tree: `git archive --format=tar` exports that exact
commit into a temporary directory, whose contents are removed on exit.
The primary source-content check pins that commit's tree object to
`087605261af92b84feef14dd04ea930ffaa79037` before exporting. Export uses an
empty temporary bare repository sharing only the cache's objects, so cached
`.git/info/attributes` cannot affect it. System/global Git configuration and
system attributes are disabled; `core.attributesFile=/dev/null`,
`core.autocrlf=false`, `core.eol=lf` and `tar.umask=0002` fix the relevant
conversion and archive settings. Attributes committed in the pinned tree
still apply. The archive SHA-256 is checked in addition to the independent
tree-object pin. Every temporary build tree excludes `unemu/`, as the release
recipe does: packaging files are not firmware build inputs. The script copies
our fragment to `.config`, runs
`make olddefconfig`, checks that the requested settings survived dependency
resolution, then runs `make`. Options hidden by disabled dependencies count
as disabled.

The script also writes `build/seabios-1.17.0-unemu6-src.tar`, exactly the
2,877,440-byte source asset of release `v1.17.0-unemu6`. It archives the same
commit with prefix `seabios-1.17.0-unemu6/` and checks
`SOURCE_ARCHIVE_SHA256` before installing it. This is the byte stream of:

```sh
GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null git -c core.autocrlf=false -c tar.umask=0002 archive --format=tar --prefix=seabios-1.17.0-unemu6/ 13dac8ec
```

All three catalogue entries pin this archive: the catalogue pins, for each
fetch script, the one archive that script builds, which holds all three
ROMs' sources and recipe. It contains `COPYING`,
`COPYING.LESSER`, the firmware sources and the LGPLv3-noticed `unemu/config`,
`unemu/vgaconfig`, `unemu/vgaconfig-bochs`, `unemu/build.sh` and
`unemu/BUILD.md`. Extracting it and running
`bash unemu/build.sh <output-directory>` rebuilds all three release ROMs with
the documented toolchain. The fixture tests check its hash, Git commit header,
prefix, fixed metadata, configuration fragments, rebuild recipe and licence
files. The committed `config`, `vgaconfig` and `vgaconfig-bochs` stay the
build inputs of this script; the fixture tests require each to equal its
`unemu/` copy in the release archive except for the first, licence-notice
line, so the release recipe and this script build from the same settings.
The local ROM filenames stay unchanged.

## ISA configuration

Every setting has a rationale in `config`; option names were **READ** in the
pinned `src/Kconfig`. Unspecified settings take that revision's defaults.

- `CONFIG_QEMU=y` retains ISA ATA, CMOS memory sizing and fw_cfg support;
  `CONFIG_ROM_SIZE=128` produces a 131,072-byte image intended for
  E0000h–FFFFFh. This choice alone does not provide the board's writable
  shadow RAM or pristine high BIOS copy.
- `SERCON=y` enables the headless console, whose port still needs the
  board-local fw_cfg `etc/sercon-port` file. `DEBUG_IO=y` and `DEBUG_LEVEL=1`
  retain POST diagnostics at the board-local debug console, port 402h.
- `BOOTMENU=n` avoids the interactive wait. Upstream boot ordering, ATA,
  floppy, PS/2 and serial BIOS services remain at their defaults.
- `MPTABLE=n` avoids the APIC read on a single-CPU ISA machine. `PIRTABLE`,
  `PCIBIOS`, PCI storage drivers and chipset-specific `VGAHOOKS` are off
  because there is no PCI bus or chipset interrupt router.
- `SMBIOS`, `ACPI`, `FW_ROMFILE_LOAD`, `ACPI_PARSE`, `PMTIMER`, `USB`,
  `USE_SMM`, `TCGBIOS` and `S3_RESUME` are off: this board has none of their
  platform tables, controllers, power-management facilities or TPM.
  `FW_ROMFILE_LOAD` controls the firmware-table relocation loader, **not**
  ordinary fw_cfg file access: serial configuration and option-ROM delivery
  still need fw_cfg.
- `XEN`, `MTRR_INIT` and `TSC_TIMER` are off because this is an ISA 386
  machine, without Xen, MTRRs or a timestamp counter. Firmware timing uses
  the PIT path.

## Reproducibility and hashes

| Input / output | SHA-256 |
|---|---|
| Pinned commit's `git archive --format=tar` (umask 0002) | `9de5cca6696360531edc2952bd08ab9f68553b92b25671ff4c2bbdee753b3b0c` |
| `build/seabios-1.17.0-unemu6-src.tar` (release source asset) | `cc261051f5d03b55b18f0b24397cbed830c2e6d03f241e0656446d033d776bc7` |
| Our `config` fragment | `d1958e10e395c8eb00ea9e99ab1c6fe86cf1acb9a0480d0f7a1b551fa4fe8e2a` |
| `bios-1.17.0-isa.bin` | `8a82992bdd89304511c05b8d1b80063aa8a1a379520d2b02e9cda7f47f803119` |

**MEASURED on 2026-11-25:** the pinned recipe passed all source, configuration
and output checks for the replacement release. It produced the 131,072-byte
BIOS (`9aace5de…`) and the unchanged 32,768-byte VGA ROM, using i686-elf GCC 15.2.0
and GNU binutils 2.46 from the flake-pinned nixpkgs on macOS arm64, with
hardening disabled. The build preserved the Kconfig settings, used version
`1.17.0-unemupc98-isa` and passed the hostname check. Two earlier independent
exports of the coprocessor-probe sources produced these same BIOS bytes.
**MEASURED on 2026-11-28:** two runs of the recipe at release
`v1.17.0-unemu2` passed every pin and reproduced the same system BIOS and
standard-VGA bytes; the third fix touches only the Bochs VBE code.
**MEASURED on 2026-11-29:** the recipe at release `v1.17.0-unemu3` passed
every pin and built the then-current system BIOS (`c9380590…`; it was `9aace5de…` through
`v1.17.0-unemu2`) and the unchanged standard-VGA and Bochs VBE ROMs; two
independent builds of the fork's release recipe gave the same bytes.
**MEASURED on 2026-11-29:** the recipe at release `v1.17.0-unemu4` passed
every pin, reproduced the unchanged system BIOS and built both new
SeaVGABIOS ROMs below; two clean builds of the fork's release recipe gave
the same bytes.

**MEASURED on 2026-12-02:** the installed `v1.17.0-unemu5` system BIOS
(`c26490bf…`) and release source archive (`bc467029…`) matched their
then-current pins. Both SeaVGABIOS ROMs
match their unchanged `v1.17.0-unemu4` hashes below.

The table above pins the published `v1.17.0-unemu6` release. Its source
archive is 2,877,440 bytes; its system BIOS is 131,072 bytes. Run the recipe
to verify the installed fixtures against these pins.

**MEASURED on 2026-12-03:** a cached ROM matching the published unemu6
system-BIOS hash passes the generic 386/486 service, FreeDOS, JemmEx,
DOS/32A, SB16/OPL3 and VBE goldens. All five NESTTEST cases pass: nested
INT 15h C0h and 86h in real mode and under JemmEx, and INT 19h reboot in
real mode. All five fail against unemu5. This verifies execution against
the release bytes; the fetch recipe and source archive still require
verification when the release fixtures are installed.

**READ:** `scripts/buildversion.py:43–57,114–131` supports release tarballs
through `.version`; `scripts/tarball.sh:23–38` packages it that way. The
script writes `.version` with `1.17.0` and supplies the nonempty make variable
`EXTRAVERSION=-unemupc98-isa`. This uses upstream's supported clean-build path
without changing the exported fork source; `VERSION` alone is not a SeaBIOS make override.
`buildversion.py` additionally requires recognized, consistent GCC/binutils
versions. A failed probe would append build time and hostname, so `fetch.sh`
requires the generated `BUILD_VERSION` to be exactly
`1.17.0-unemupc98-isa` as the primary guard. A second check greps the raw
image for the upstream dirty-build suffix `-YYYYMMDD_HHMMSS-<hostname>`
followed by our distributor suffix, failing without printing that identity.
This avoids rejecting unrelated strings when a hostname is short or common.
The fixed version contains no time, user or host name. The ROM also records
compiler/binutils versions, so the pinned flake toolchain and final output
hash remain part of reproducibility.
Updating nixpkgs with `nix flake update` can change GCC/binutils and the
embedded `BUILD_TOOLS` string. The output hash then fails until the new
toolchain's output is reviewed and deliberately re-pinned; there is no
separate nixpkgs input for firmware.
The two matching builds above establish byte-for-byte reproducibility with
that toolchain on macOS arm64.

The script checks the tree object and both input hashes, image size, version,
absence of a dirty-build hostname suffix and output hash before copying
`out/bios.bin` to the fixture path. A mismatch requires reviewing inputs and
toolchain before deliberately changing a pin.

QEMU's prebuilt rel-1.17.0 `bios.bin`, SHA-256
`3dfd946d0c03ab0e022f84f10c3eb5f1dd507761f73e7d8067511ba35a10f776`,
**is not used**. It differs on purpose: its configuration enables MPTABLE
and other QEMU platform features that this ISA build disables. Its hash is
recorded as comparison provenance in the firmware design document's Sources,
not as the expected output of this recipe.

## Standard VGA ROM

The same command also builds `build/vgabios-1.17.0-stdvga.bin` from the same
pinned source archive, in a separate temporary export. The stable output lives
under the already ignored `build/` directory; no ROM binary is committed.
The catalogue ID is `seavgabios-1.17.0-unemu4-stdvga`, with role video BIOS
and fits for `generic-386-isa` and `generic-486-isa`. Releases
`v1.17.0-unemu1` to `v1.17.0-unemu3` built the same bytes
(`1adc6c0f…`, catalogued as `seavgabios-1.17.0-unemu1-stdvga`); release
`v1.17.0-unemu4` changes them with the fifth fix, which is common
SeaVGABIOS code.

**READ:** `vgasrc/Kconfig` directly offers `CONFIG_VGA_STANDARD_VGA` for the
original IBM 256 KiB VGA. `vgasrc/vgahw.h` dispatches it to `stdvga_*`.
`CONFIG_VGA_PCI=n` removes the PCI data pointer from the option-ROM header;
`CONFIG_VGA_VBE=n` avoids unsupported extensions. The Bochs variant is
unnecessary: `bochsvga_setup` would probe ports 1CEh/1CFh and fall back to
standard VGA when its DISPI ID readback fails. The chosen variant does not
probe those ports. The existing extra INT 10h stack remains enabled.

| Input / output | SHA-256 |
|---|---|
| Our `vgaconfig` fragment | `370f78d9c30db41bd155d7b360fbf5cd0d6e26e390e19c106c14d32dbf5b5d40` |
| `build/vgabios-1.17.0-stdvga.bin` | `b4488542de4482bfd722f24ea746aa76e31e6889d787ea26189d16bfd7f72561` |

**MEASURED on 2026-11-24**, for the bytes of releases `v1.17.0-unemu1` to
`v1.17.0-unemu3`: two independent builds in different temporary
exports produced identical images (`cmp`), using the
same GCC 15.2.0 / binutils 2.46 firmware toolchain as the system BIOS. Both
builds also passed the unchanged system BIOS hash. A review of the linked
16-bit disassembly found no post-386 instructions: in particular no BSWAP,
WBINVD/INVD/INVLPG, CPUID, timestamp/MSR, XADD/CMPXCHG, CMOV or SIMD
instructions. This is an instruction audit, not exhaustive execution coverage.
The previously noted system-BIOS WBINVD in an unreachable PCI path is not
part of this VGA ROM. **MEASURED on 2026-11-29:** the `v1.17.0-unemu4`
build's `build/vgabios.disasm` again contains none of those mnemonics.

The expected image size is 32,768 bytes. Its version is fixed at
`1.17.0-unemupc-stdvga`; its 55AAh header, 40h length byte and checksum
are checked by normal firmware loading. `fetch.sh` checks the config, source,
output size, version and output hash before installing the image. It leaves
`build/vgabios.disasm`, made with `i686-elf-objdump -d -M i8086` on the
linked `vgarom.o`, for a symbol-aware 16-bit minimum-CPU audit.

**READ:** two diagnostic details matter when interpreting the probes.
`src/optionroms.c:429–483` prints `No VGA found, scan for other display`
after the PCI search and **before** loading `vgaroms/` files. This notice
persists on a successful non-PCI machine; it does not mean fw_cfg deployment
failed. Removing it requires a separate fork change, since the system BIOS
bytes are pinned here. Tests instead require option-ROM execution, an
installed VGA INT 10h handler, the VGA initialization diagnostics and the
font-rendered POST screen.

SeaVGABIOS's port-debug path also cannot use the system BIOS's
`DebugOutputPort VARFSEG`: the VGA linker discards that weak section
(`src/types.h:70`, `vgasrc/vgalayout.lds.S`). **MEASURED:** the initial
port-debug build loaded the port from CS:0000h, the ROM signature, and emitted
no banner at 402h. `vgaconfig` therefore selects the supported serial-debug
path on COM1 instead. The system BIOS still logs at 402h and mirrors its
console to COM1; SeaVGABIOS initialization lines appear on COM1. No emulator
port alias or firmware-source patch hides either diagnostic issue.

## Bochs VBE ROM

The same command also builds `build/vgabios-1.17.0-bochs.bin`, SeaVGABIOS's
Bochs VBE variant, from the same pinned source archive in its own temporary
export. It is the video BIOS of `machines/generic-486-seabios-vbe.toml`,
whose `vga` card has `model = "bochs-vbe"`. The catalogue ID is
`seavgabios-1.17.0-unemu4-bochs`, with role video BIOS and fits for
`generic-386-isa` and `generic-486-isa`. Release `v1.17.0-unemu4` publishes
it as `seavgabios-bochs.bin` (releases `v1.17.0-unemu2` and `v1.17.0-unemu3`
published the earlier bytes, `404d99b0…`, catalogued as
`seavgabios-1.17.0-unemu2-bochs`), and the release's `unemu/build.sh` rebuilds it
from `unemu/vgaconfig-bochs`; our committed `vgaconfig-bochs` matches that
file apart from its licence-notice line.

**READ:** `vgasrc/Kconfig` offers `CONFIG_VGA_BOCHS` ("QEMU/Bochs VBE
SVGA") with the `VGA_BOCHS_STDVGA` variant; `vgasrc/vgahw.h` dispatches it
to `bochsvga_*`, which fall back to `stdvga_*` when DISPI is absent or
disabled. `bochsvga_setup` (`vgasrc/bochsvga.c`) writes and reads back the
DISPI ID at 1CEh/1CFh, then reads the video memory size and the GETCAPS
maxima and removes modes that exceed them. With `CONFIG_VGA_PCI=n` it skips
the PCI BAR lookup and keeps the linear framebuffer at the fixed
`VBE_DISPI_LFB_PHYSICAL_ADDRESS`, E0000000h, which is where the card maps
it. `CONFIG_VGA_VBE=y` enables the VBE functions (`vgasrc/vbe.c`), which
report VBE version 3.0. The serial-debug settings match `vgaconfig`.

| Input / output | SHA-256 |
|---|---|
| Our `vgaconfig-bochs` fragment | `80d550bdb1ff17be47e8a6d2438fb633edd7ceac65b729312b4d93549d35cc50` |
| `build/vgabios-1.17.0-bochs.bin` | `080a46fa66f9e8ccfbfd668812a40a4841c9ccf77817081f8a8f677936cfdf32` |

**MEASURED on 2026-11-28:** two builds from release `v1.17.0-unemu2` in
different temporary exports produced identical 39,424-byte images of that
release's bytes, with the same GCC 15.2.0 / binutils 2.46 firmware toolchain;
both also reproduced the pinned system BIOS and standard-VGA hashes.
**MEASURED on 2026-11-29:** release `v1.17.0-unemu4` builds the hash above,
equal to the release's `seavgabios-bochs.bin` asset, at the same size. The version is fixed at
`1.17.0-unemupc-bochs`. The image is 38.5 KiB, longer than the 32 KiB
standard-VGA build: the mode table and the DISPI and VBE code do not fit
32 KiB. SeaBIOS deploys it from C0000h, and the next option ROM may start at
the following 2 KiB boundary (`src/optionroms.c`, `rom_reserve`). The
generic boards accept a fw_cfg video ROM up to E0000h, a static bound at the
system BIOS image; SeaBIOS's runtime limit (`rom_get_max`) may be lower. `fetch.sh` leaves
`build/vgabios-bochs.disasm`; its mnemonics contain no post-386
instruction (no BSWAP, CPUID, WBINVD/INVD/INVLPG, timestamp/MSR,
XADD/CMPXCHG, CMOV or SIMD; checked again for `v1.17.0-unemu4`). This is
an instruction audit, not execution coverage.

**4 bpp planar modes.** The card refuses BPP 4 (the write is ignored; see
`crates/devices/src/bochs_vbe.rs`). Upstream `bochsvga_setup` dropped modes
only for width, depth above the GETCAPS maximum and memory, so it kept the
MM_PLANAR modes 102h, 104h and 106h, and 4F02h for them reported success
while the card kept its previous depth. The fork's third fix writes each
mode's depth to BPP at init, while DISPI is disabled, reads it back and
removes the refused ones. **MEASURED:** this ROM logs `Removing mode` for
102h, 104h and 106h, they are absent from the 4F00h mode list, and after
mode 111h, 4F02h for mode 102h returns 014Fh (function failed) with the DISPI
BPP register still at 16. Bochs and QEMU accept every depth in the mode
table, so their mode lists do not change.

## Provenance and licence

Upstream is [SeaBIOS](https://github.com/coreboot/seabios), with project-level
licence **LGPL-3.0-only**. **READ at the pinned revision:**
`docs/Download.md:1–2` permits distribution under GNU LGPLv3;
`src/post.c:1–6`, `src/sercon.c:1–5`, `src/hw/ata.c:1–6`,
`vgasrc/vgainit.c:1–7`, `vgasrc/stdvga.c:1–7`, `vgasrc/bochsvga.c:1–7`,
`vgasrc/vbe.c:1–7` and
`Makefile:1–5` likewise name GNU LGPLv3 without an "or later" grant.
`COPYING.LESSER:1–16` contains LGPL version 3 and incorporates GPLv3.
Its later-version provision (`COPYING.LESSER:151–156`) requires the library
to grant "or any later version"; it does not itself grant that permission.

Other licence notices **READ** in that same source tree are:

- BSD: `src/sha256.c:1–11`, `src/sha512.c:1–11`,
  `src/std/LegacyBios.h:12–19` and the ACPI table-structure notice in
  `src/std/acpi.h:32–33`.
- LZMA SDK 4.40: `src/fw/lzmadecode.c:1–20` and
  `src/fw/lzmadecode.h:1–20` offer a choice of GNU LGPL or Common Public
  License (CPL), with a special linking exception.
- The build-time `scripts/buildversion.py:6` header names GNU GPLv3.

These notices are not a complete per-file licence audit.
No upstream licence text or source bytes are committed here. The source and
its licence files remain obtainable at the pinned commit in the cached clone
and in the verified release source archive.
The ROM is an external firmware fixture, not linked into the emulator;
the fork carries the documented compatibility fixes, while this recipe adds
only our configuration and fixed release-packaging version metadata.
