// Copyright The Rusted Firmware-A Contributors.
//
// SPDX-License-Identifier: BSD-3-Clause

//! RF-A deployment for QEMU.

#![no_main]
#![no_std]

mod bl2_params;
mod holding_pen;
mod psci;

use self::{
    holding_pen::hold_pen_init,
    psci::{PSCI_STATE_COUNT, QemuPsciPlatformImpl, gpio_init},
    bl2_params::PlatParamsFromBl2,
};
use arm_pl011_uart::{PL011Registers, Uart, UniqueMmioPointer};
#[cfg(feature = "pauth")]
use core::arch::asm;
#[cfg(not(feature = "sel2"))]
use core::cell::RefCell;
use core::{mem::offset_of, ptr::NonNull};
#[cfg(feature = "pauth")]
use rf_a_core::reexports::arm_sysregs::el0::accessors::read_cntpct_el0;
use rf_a_core::reexports::spin::Once;
use rf_a_core::{
    all_asm, asm_macros_common, asm_macros_common_purge,
    context::{CoreIndex, EntryPointInfo},
    cpu::qemu_max::QemuMax,
    cpu_extensions::{
        CpuExtension, csv2_2::Csv2_2, gcs::Gcs, hcx::Hcx, mte2::MemoryTagging, sctlr2::Sctlr2,
        simd::Simd,
    },
    crash_console::pl011::Pl011CrashConsole,
    debug::DEBUG,
    define_cpu_ops, define_errata_list,
    dram::zeroed_mut,
    gic_debug_macros, gic_debug_macros_purge,
    gicv3::{Gic, GicConfig, InterruptConfig},
    logger::{
        HybridLogger, LockedWriter,
        inmemory::{MemoryLogger, PerCoreMemoryLogger},
    },
    naked_asm,
    pagetable::{
        El3PageTable, MT_DEVICE, MT_MEMORY_EL3,
        early_pagetable::{EarlyRegion, define_early_mapping},
    },
    panic_handler,
    platform::Platform,
    reexports::{
        aarch64_paging::paging::MemoryRegion,
        arm_gic::{
            IntId, Trigger,
            gicv3::{
                Group,
                SecureIntGroup,
                registers::{Gicd, GicrSgi},
            },
        },
        arm_sysregs::el3::registers::IccSreEl3,
        spin::mutex::SpinMutexGuard,
    },
    services::{
        Service,
        arch::{Arch, ArchPlatform, SocVersion},
        errata_management::ErrataManagement,
        psci::PsciPlatformInterface,
    },
    statics,
};
use rf_a_core::{
    context::{CpuStates, World},
    platform::exception_free,
};
use rf_a_arm_common::core_index::UniformCoreIndex;
#[cfg(not(feature = "sel2"))]
use rf_a_core::{
    cpu_extensions::simd::simd_sel1::SveCpuContext,
    reexports::percore::{self, ExceptionLock, derive::percore},
};

const DEVICE0_BASE: usize = 0x0800_0000;
const DEVICE0_SIZE: usize = 0x0100_0000;
const DEVICE1_BASE: usize = 0x0900_0000;
const DEVICE1_SIZE: usize = 0x00c0_0000;
const SEC_SRAM_BASE: usize = 0x0e00_0000;
const SHARED_RAM_BASE: usize = SEC_SRAM_BASE;
const SHARED_RAM_SIZE: usize = 0x0000_1000;
const SHARED_RAM: MemoryRegion =
    MemoryRegion::new(SHARED_RAM_BASE, SHARED_RAM_BASE + SHARED_RAM_SIZE);
const DEVICE0: MemoryRegion = MemoryRegion::new(DEVICE0_BASE, DEVICE0_BASE + DEVICE0_SIZE);
const DEVICE1: MemoryRegion = MemoryRegion::new(DEVICE1_BASE, DEVICE1_BASE + DEVICE1_SIZE);
const BL31_BASE: usize = 0x4000_0000;
const BL32_BASE: usize = 0x0e10_0000;
const BL31_TRANSFER_LIST_SIZE: usize = 0x0000_8000;
const BL31_TRANSFER_BASE: u64 = (BL32_BASE - BL31_TRANSFER_LIST_SIZE) as u64;
static BL32_HANDOFF: Once<[u64; 4]> = Once::new();
static BL33_HANDOFF: Once<EntryPointInfo> = Once::new();

const GICD_BASE: usize = 0x0388_1000;
const GICR_BASE: usize = 0x0388_2000;

const TRUSTED_MAILBOX_BASE: usize = SHARED_RAM_BASE;

/// Base address of the secure world PL011 UART, aka. UART1.
const UART1_BASE: usize = 0x0904_0000;
const PL011_BASE_ADDRESS: *mut PL011Registers = UART1_BASE as _;
/// Base address of GICv3 distributor.
const GICD_BASE_ADDRESS: *mut Gicd = GICD_BASE as _;
/// Base address of the first GICv3 redistributor frame.
const GICR_BASE_ADDRESS: *mut GicrSgi = GICR_BASE as _;

/// The number of CPU clusters.
const CLUSTER_COUNT: usize = 4;
/// The maximum number of CPUs in each cluster.
const MAX_CPUS_PER_CLUSTER: usize = 2;

/// The per-core log buffer size in bytes. We subtract the size of the metadata so that the total
/// size of each `MemoryLogger` will be 1024 bytes.
const LOG_BUFFER_SIZE: usize = 1024 - size_of::<MemoryLogger<0>>();

const SDEI_SGI: IntId = IntId::sgi(8);
const SDEI_SGI_CONFIG: InterruptConfig = InterruptConfig {
    priority: 0x60,
    group: Group::Secure(SecureIntGroup::Group0),
    trigger: Trigger::Edge,
};

const WDT_SPI: IntId = IntId::spi(17);
const WDT_SPI_CONFIG: InterruptConfig = InterruptConfig {
    priority: 0x40,
    group: Group::Secure(SecureIntGroup::Group0),
    trigger: Trigger::Edge,
};

zeroed_mut! {
    /// Per-core in-memory loggers.
    MEMORY_LOGGERS, [MemoryLogger<LOG_BUFFER_SIZE>; TgCoreIndex::CORE_COUNT], unsafe(link_section = ".bss2.dram")
}

/// The aarch64 'virt' machine of the QEMU emulator.
struct Qemu;

define_cpu_ops!(Qemu, [QemuMax]);
define_errata_list!(Qemu, []);

define_early_mapping!(
    Qemu,
    [
        EarlyRegion {
            address_range: bl2_params::BL2_BASE..BL31_BASE,
            attributes: rf_a_core::pagetable::MT_RO_DATA_EL3
        },
        EarlyRegion {
            address_range: BL31_BASE..BL32_BASE,
            attributes: MT_MEMORY_EL3
        },
        EarlyRegion {
            address_range: DEVICE1_BASE..(DEVICE1_BASE + DEVICE1_SIZE),
            attributes: MT_DEVICE
        }
    ]
);

statics!(Qemu);
all_asm!(Qemu);
panic_handler!();

type TgCoreIndex = UniformCoreIndex<CLUSTER_COUNT, MAX_CPUS_PER_CLUSTER, 1>;

struct ArchPlatformImpl;

impl ArchPlatform for ArchPlatformImpl {
    fn soc_version(&self) -> SocVersion {
        SocVersion::new(0, 0, 0)
    }

    fn soc_revision(&self) -> u32 {
        0
    }
}

static ARCH: Arch<ArchPlatformImpl, Qemu> = Arch::new(ArchPlatformImpl);
static ERRATA_MANAGEMENT: ErrataManagement<Qemu> = ErrataManagement::new();

static PLATFORM_SERVICES: [&'static dyn Service; 2] = [&ARCH, &ERRATA_MANAGEMENT];

static BL2_PARAMS: Once<PlatParamsFromBl2> = Once::new();

#[cfg(not(feature = "sel2"))]
#[percore]
static NWD_SVE_CONTEXT: ExceptionLock<RefCell<SveCpuContext>> =
    ExceptionLock::new(RefCell::new(SveCpuContext::EMPTY));

#[cfg(not(feature = "sel2"))]
static SIMD: Simd = Simd::sve(512, false, &NWD_SVE_CONTEXT);

#[cfg(feature = "sel2")]
static SIMD: Simd = Simd::sve(512, false);

// SAFETY: `dump_registers` is a naked function which doesn't use the stack, and only clobbers the
// registers it is documented to clobber.
unsafe impl Platform for Qemu {
    const CACHE_WRITEBACK_GRANULE: usize = 1 << 6;

    type LogSinkImpl = HybridLogger<
        PerCoreMemoryLogger<'static, { TgCoreIndex::CORE_COUNT }, LOG_BUFFER_SIZE, Self>,
        LockedWriter<Uart<'static>>,
    >;
    type PageTable = El3PageTable<{ Self::PAGE_HEAP_PAGE_COUNT }>;
    type CoreIndexImpl = TgCoreIndex;
    type PsciPlatformImpl = QemuPsciPlatformImpl;
    type CrashConsoleImpl = Pl011CrashConsole<UART1_BASE, 1, 115_200>;

    const GIC_CONFIG: GicConfig = GicConfig {
        interrupts_config: &[
            (SDEI_SGI, SDEI_SGI_CONFIG),
            (WDT_SPI, WDT_SPI_CONFIG)
        ],
    };

    const CPU_EXTENSIONS: &'static [&'static dyn CpuExtension] =
        &[&Csv2_2, &Gcs, &Hcx, &MemoryTagging, &Sctlr2, &SIMD];

    fn init_with_early_mapping(_arg0: u64, _arg1: u64, _arg2: u64, _arg3: u64) {
        // SAFETY: `PL011_BASE_ADDRESS` is the base address of a PL011 device, and nothing else
        // accesses that address range. The address is valid both with the early mapping and the
        // main one, as it's within the `DEVICE1` region that is identity mapped in both cases.
        let uart_pointer =
            unsafe { UniqueMmioPointer::new(NonNull::new(PL011_BASE_ADDRESS).unwrap()) };    
        LOGGER
            .init(HybridLogger::new(
                PerCoreMemoryLogger::new(SpinMutexGuard::leak(MEMORY_LOGGERS.lock()).each_mut()),
                LockedWriter::new(Uart::new(uart_pointer)),
            ))
            .expect("Failed to initialise logger");

        BL33_HANDOFF.call_once(|| bl2_params::bl33_entry(_arg0 as usize));
        BL32_HANDOFF.call_once(|| {
            use tf_firmware_handoff::{TransferList, entries::DtFormattedSpmcManifest};

            assert_eq!(
                _arg1, 0x1_4a0f_b10b,
                "invalid AArch64 transfer-list convention"
            );
            assert_eq!(
                _arg3, BL31_TRANSFER_BASE,
                "unexpected secure transfer-list address"
            );
            // SAFETY: BL2 initialized this reserved SRAM window. The early mapping identity-maps
            // it read/write, outside BL31 (including BSS2), and BL32 has not started yet.
            let region = unsafe {
                core::slice::from_raw_parts_mut(_arg3 as *mut u8, BL31_TRANSFER_LIST_SIZE)
            };
            let list = TransferList::new(region).expect("invalid secure transfer list");
            let manifest = list
                .get::<DtFormattedSpmcManifest>()
                .expect("SPMC manifest missing");
            assert!(!manifest.manifest_image.is_empty(), "empty SPMC manifest");
            [manifest.manifest_image.as_ptr() as u64, _arg1, 0, _arg3]
        });

        BL2_PARAMS.call_once(|| {
            // Use zerocopy to materialize the BL2 parameters from the raw pointer.
            // SAFETY: `_arg1` must point to a valid BL2 parameter structure of type `PlatParamsFromBl2`.
            let bl2_params = PlatParamsFromBl2::from_bytes(unsafe { core::slice::from_raw_parts(_arg1 as *const u8, size_of::<PlatParamsFromBl2>()) });
            
            // Do some sanity checks on the BL2 parameters before returning.
            assert!(bl2_params.is_some(), "invalid BL2 parameters");
            let bl2_params = bl2_params.unwrap();

            assert!(bl2_params.DramSize != 0, "invalid DRAM size");
            assert!(bl2_params.DramBase != 0, "invalid DRAM base");
            assert!(bl2_params.UartId >= 0, "invalid UART ID");
            assert!(
                bl2_params.DramBase == BL31_BASE as u64,
                "unexpected DRAM base for BL31"
            );
            bl2_params
        });

        // TODO: Initialize the profiler and log an entry

        // Delay timer does not need explicit initialization as it is handled by the SEL1Timer implementation.

        // 
    }

    fn init(_arg0: u64, _arg1: u64, _arg2: u64, _arg3: u64) {
        // TODO: BP: Add setup entry

        GIC.call_once(|| {
            // SAFETY: `GICD_BASE_ADDRESS` is a unique pointer to the Qemu's GICD register block.
            let gicd = unsafe { UniqueMmioPointer::new(NonNull::new(GICD_BASE_ADDRESS).unwrap()) };
            let gicr_base = NonNull::new(GICR_BASE_ADDRESS).unwrap();
            // SAFETY: `gicr_base` points to a continuously mapped GIC redistributor memory area
            // until the last redistributor block. There are no other references to this address
            // range.
            unsafe { Gic::new(gicd, gicr_base).unwrap() }
        });

        BL2_PARAMS.
        
                gpio_init();
                // Initialise hold pen for all secondary cores.
                hold_pen_init();
    }

    fn map_extra_regions(page_table: &mut Self::PageTable) {
        // SAFETY: Nothing is being unmapped, and the regions being mapped have the correct
        // attributes.
        unsafe {
            page_table.map_region(&SHARED_RAM, MT_DEVICE);
            page_table.map_region(&DEVICE0, MT_DEVICE);
            page_table.map_region(&DEVICE1, MT_DEVICE);
        }
    }

    // This is only a toy implementation to generate a seemingly random 128-bit key from FP, LR and
    // cntpct_el0 values. A production system must re-implement this function to generate keys from
    // a reliable entropy source.
    #[cfg(feature = "pauth")]
    fn init_apkey() -> u128 {
        let return_addr: u64;
        let frame_addr: u64;
        let cntpct = read_cntpct_el0().physicalcount();

        // SAFETY: We are just reading general purpose registers.
        unsafe {
            asm!("mov {0}, x30", out(reg) return_addr, options(nomem, nostack, preserves_flags));
            asm!("mov {0}, x29", out(reg) frame_addr, options(nomem, nostack, preserves_flags));
        }

        let key_lo = (return_addr << 13) ^ frame_addr ^ cntpct;
        let key_hi = (frame_addr << 15) ^ return_addr ^ cntpct;

        ((key_hi as u128) << 64) | (key_lo as u128)
    }

    fn services() -> &'static [&'static dyn Service] {
        &PLATFORM_SERVICES
    }

    // Take this as our static handler for group 0 interrupts.
    fn handle_group0_interrupt(int_id: IntId) {
        match int_id {
            SDEI_SGI => {
                // Handle SDEI SGI interrupt
            },
            WDT_SPI => {
                // Handle WDT SPI interrupt
                exception_free(|token| {
                    CpuStates::cpu_state(token)[World::NonSecure]
                        .el3_state
                        .elr_el3 = new_entrypoint;
                });
            },
        }
    }

    fn secure_entry_point() -> EntryPointInfo {
        let core_linear_id = TgCoreIndex::local_index() as u64;
        let [x0, x1, x2, x3] = *BL32_HANDOFF.get().expect("BL32 handoff not initialized");
        EntryPointInfo {
            pc: 0x0e10_0000,
            args: [x0, x1, x2, x3, core_linear_id, 0, 0, 0],
        }
    }

    fn non_secure_entry_point() -> EntryPointInfo {
        return BL33_HANDOFF
            .get()
            .expect("BL33 handoff not initialized")
            .clone();
    }

    fn psci_platform() -> Option<Self::PsciPlatformImpl> {
        Some(QemuPsciPlatformImpl::new())
    }

    /// Dumps relevant GIC and CCI registers.
    ///
    /// Clobbers x0-x11, x16, x17, sp.
    #[unsafe(naked)]
    unsafe extern "C" fn dump_registers() {
        naked_asm!(
            asm_macros_common!(),
            gic_debug_macros!(),
            "mov_imm x16, {GICD_BASE}",
            "arm_print_gic_regs",
            "ret",
            gic_debug_macros_purge!(),
            asm_macros_common_purge!(),
            DEBUG = const DEBUG as i32,
            ICC_SRE_SRE_BIT = const IccSreEl3::SRE.bits(),
            GICD_BASE = const GICD_BASE,
            GICD_ISPENDR = const offset_of!(Gicd, ispendr),
        );
    }
}
