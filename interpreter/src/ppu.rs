pub mod lcd;
pub mod oam;
pub mod tiles;

mod bg_fetcher;
mod dma;
mod obj_fetcher;
mod palette;
mod registers;

use std::{array, assert_matches, collections::VecDeque};

pub use registers::{LcdControl, LcdStatus, StatMode};

use hw_constants::{
    OAM_END, OAM_SIZE, PostBoot, VRAM_END, VRAM_SIZE, VRAM_START,
    io_regs::{BGP, LCDC, LY, LYC, OBP0, OBP1, SCX, SCY, STAT, WX, WY},
};
use palette::Palette;
use registers::IoRegisters;

use crate::ppu::{bg_fetcher::ColorIndex, dma::Dma, lcd::Lcd, oam::Attributes};

// This PPU implementation is heavily modelled off of DocBoy's with a few optimisations and a bit of refactoring to make it more rust-y.
// None of these timings or quirks were discovered by me, full credit belongs to: https://github.com/Docheinstein/docboy/

const BYTES_OAM_TILE_NUMBER: u8 = 2;

const OAM_START: u16 = 0xFE00;

const TILE_WIDTH: u8 = 8;
const TILE_HEIGHT: u8 = 8;
const TILE_DOUBLE_HEIGHT: u8 = 16;
const TILE_BYTES: u8 = 16;
const TILE_ROW_BYTES: u8 = 2;

const TILEMAP_WIDTH: u8 = 32;
const TILEMAP_HEIGHT: u8 = 32;
const TILEMAP_CELL_BYTES: u8 = 1;

const OAM_ENTRY_BYTES: u8 = 4;

const OBJ_COLOR_INDEX_TRANSPARENT: u8 = 0;

const NUMBER_OF_COLORS: u8 = 4;

const BITS_PER_PIXEL: u8 = 2;
const NUMBER_OF_COLOR_INDEXES: u8 = 4;

fn is_obj_opaque(color_index: u8) -> bool {
    color_index != OBJ_COLOR_INDEX_TRANSPARENT
}

#[derive(Debug)]
enum TickSelector {
    OamScanEven,
    OamScanOdd,
    OamScan77,
    OamScanDone,
    OamScanAfterTurnOn,
    OamScanAfterTurnOn78,
    OamScanAfterTurnOn79,
    PixelTransferDummyLx0,
    PixelTransferDiscardLx0,
    PixelTransferDiscardLx0Wx0Scx,
    PixelTransferLx0,
    PixelTransferLx8,
    Hblank,
    Hblank452,
    Hblank453,
    Hblank454,
    Hblank455,
    HblankLastLine,
    HblankLastLine453,
    HblankLastLine454,
    HblankLastLine455,
    HblankFirstLineAfterTurnOn,
    Vblank,
    Vblank453,
    Vblank454,
    Vblank455,
    VblankLastLine,
    VblankLastLine2,
    VblankLastLine3,
    VblankLastLine4,
    VblankLastLine7,
    VblankLastLine453,
    VblankLastLine454,
    VblankLastLine455,
}

// (me) TODO: Possibly refactor this out into a separate file once this is all working.
#[derive(Debug)]
enum FetcherTickSelector {
    BgWinPrefetcherGetTile0,
    BgPrefetcherGetTile0,
    BgPrefetcherGetTile1,
    BgPixelSliceFetcherGetTileDataLow0,
    BgPixelSliceFetcherGetTileDataLow1,
    BgPixelSliceFetcherGetTileDataHigh0,
    BgPixelSliceFetcherGetTileDataHigh1,
    WinPrefetcherGetTile1,
    WinPixelSliceFetcherGetTileDataLow0,
    WinPixelSliceFetcherGetTileDataLow1,
    WinPixelSliceFetcherGetTileDataHigh0,
    WinPixelSliceFetcherGetTileDataHigh1,
    BgWinPixelSliceFetcherGetTileDataHigh1,
    ObjPrefetcherGetTile0,
    ObjPrefetcherGetTile1,
    ObjPixelSliceFetcherGetTileDataLow0,
    ObjPixelSliceFetcherGetTileDataLow1,
    ObjPixelSliceFetcherGetTileDataHigh0,
    ObjPixelSliceFetcherGetTileDataHigh1AndMergeWithObjFifo,
    PixelSliceFetcherIdle,
}

struct PendingWrite {
    countdown: u8,
    value: u8,
}

struct OamScanEntry {
    number: u8, // [0, 40)
    y: u8,
}

#[derive(Clone, Copy)]
struct BgPixel {
    color_index: ColorIndex,
}

#[derive(Clone, Copy)]
struct ObjPixel {
    color_index: ColorIndex,
    attributes: u8,
    number: u8, // TODO: probably can be removed since oam scan is ordered by number
    x: u8,
}

struct OamBusWord {
    a: u8,
    b: u8,
}

struct OamScan {
    count: u8, // [0, 10]
    index: u8, // [0, 40]
}

struct InitialScx {
    to_discard: u8, // [0, 8)
    discarded: u8,  // [0, 8)
}

struct PixelTransfer {
    initial_scx: InitialScx,
}

// Window
struct Window {
    active_for_frame: bool, // window activated for the frame
    wly: u8,                // window line counter

    activating: bool,     // window hit but not activated yet
    active: bool,         // currently rendering window
    just_activated: bool, // first fetch of this window streak
}

struct InterruptedFetch {
    has_data: bool,
    tile_data_low: u8,
    tile_data_high: u8,
}

// Bg/Window Prefetcher
struct Bwf {
    lx: u8, // [0, 256), advances 8 by 8
    tilemap_tile_vram_addr: u16,

    tile_number: u8, // [0, 256)

    interrupted_fetch: InterruptedFetch,
}

// Window Prefetcher
struct Wf {
    tilemap_x: u8,
}

struct ObjPrefetcher {
    entry: OamScanEntry, // hit obj
    tile_number: u8,     // [0, 256)
    attributes: u8,
}

struct PixelSliceFetcher {
    tile_data_vram_address: u16,
    tile_data_low: u8,
    tile_data_high: u8,
}

pub struct VramBus {
    pub vram: Box<[u8; VRAM_SIZE as usize]>,
    acquired_by_ppu: bool,
    // (me) TODO!!!
}

impl VramBus {
    fn acquire(&mut self) {
        self.acquired_by_ppu = true;
    }

    fn release(&mut self) {
        self.acquired_by_ppu = false;
    }

    fn is_acquired_by_this(&self) -> bool {
        self.acquired_by_ppu
    }
}

pub struct OamBus {
    pub oam: Box<[u8; OAM_SIZE as usize]>,

    address: u16,

    acquired_by_ppu: bool,
    acquired_by_dma: bool,
    // (me) TODO!!!
}

impl OamBus {
    fn acquire(&mut self) {
        self.acquired_by_ppu = true;
    }

    fn release(&mut self) {
        self.acquired_by_ppu = false;
    }

    fn is_acquired_by_this(&self) -> bool {
        self.acquired_by_ppu
    }

    fn is_acquired_by_dma(&self) -> bool {
        self.acquired_by_dma
    }

    fn read_word_request(&mut self, addr: u16) {
        // (me) TODO!!!

        /*
            static_assert(Dev == Device::Ppu);

            set_bit<R<Dev>>(requests);

        #ifndef ENABLE_CGB
            // If PPU is reading while CPU is accessing OAM, OAM Bug Corruption might happen.
            // There are several corruption patterns based on the following conditions:
            // - whether CPU is reading/writing
            // - the address read/write by CPU
            // - the address read by PPU
            //
            // The following patterns have been tested on a real DMG, but note that
            // some of them are not deterministic at all even on real hardware.

            const uint8_t oam_addr = addr - Specs::MemoryLayout::OAM::START;
            const uint8_t row_addr = discard_bits<3>(oam_addr + 4);

            if (oam_addr == 0x00 && mcycle_write.happened) {
                if (address & 0x04) {
                    if (address & 0x02) {
                        if (address & 0x01) {
                            oam_bug_write_00_7();
                        } else {
                            oam_bug_write_00_6();
                        }
                    } else {
                        if (address & 0x01) {
                            oam_bug_write_00_5();
                        } else {
                            oam_bug_write_00_4();
                        }
                    }
                } else {
                    if (address & 0x02) {
                        if (address & 0x01) {
                            oam_bug_write_00_3();
                        } else {
                            oam_bug_write_00_2();
                        }
                    } else {
                        oam_bug_write_00_0();
                    }
                }
            } else if (test_bit<R<Device::Cpu>>(requests)) {
                if (oam_addr == 0x00) {
                    oam_bug_read_00();
                } else if (mod<16>(oam_addr) == 12) {
                    if (oam_addr == 0x9C) {
                        if (address & 0x04) {
                            if (address & 0x02) {
                                oam_bug_read_9c_6();
                            } else {
                                oam_bug_read_9c_0_4();
                            }
                        } else {
                            if (address & 0x02) {
                                oam_bug_read_9c_2();
                            } else {
                                oam_bug_read_9c_0_4();
                            }
                        }
                    } else {
                        oam_bug_read_write(row_addr);
                    }
                } else {
                    oam_bug_read(row_addr);
                }
            } else if (test_bit<W<Device::Cpu>>(requests) || test_bit<W<Device::Idu>>(requests)) {
                if (oam_addr == 0x9C) {
                    if (test_bit<W<Device::Cpu>>(requests)) {
                        if (address & 0x04) {
                            if (address & 0x02) {
                                oam_bug_write_9c_6();
                            } else {
                                oam_bug_write_9c_4();
                            }
                        } else {
                            if (address & 0x02) {
                                oam_bug_write_9c_2();
                            } else {
                                oam_bug_write_9c_0();
                            }
                        }
                    }
                } else {
                    oam_bug_write(row_addr);
                }
            }
        #endif

            // PPU does not overwrite the address in the address bus.
            // i.e. if DMA write is in progress we end up reading from such address instead.
            // [hacktix/strikethrough]
            if (!test_bits_any<W<Device::Cpu>, W<Device::Dma>, W<Device::Idu>>(requests)) {
                address = addr;
            }
            */

        // (me) TODO: Actually prevent address from being set by the PPU when in use by another device
        self.address = addr;
    }

    fn flush_read_word_request(&mut self) -> OamBusWord {
        // (me) TODO!!!

        /* static_assert(Dev == Device::Ppu);

        reset_bit<R<Dev>>(requests);*/

        // Discard the last bit: base address for read word is always even.
        let oam_address: u16 = (self.address - OAM_START) & 0b1111_1111_1111_1110;

        OamBusWord {
            a: self.oam[oam_address as usize],
            b: self.oam[(oam_address + 1) as usize],
        }
    }
}

pub struct Ppu {
    pub registers: IoRegisters,
    tick_selector: TickSelector,
    fetcher_tick_selector: FetcherTickSelector,

    last_stat_irq: bool,
    enable_lyc_eq_ly_irq: bool,
    pending_stat_irq: bool,

    // Dots this scanline
    pub dots: u16, // [0, 456)
    lx: u8,        // LX=X+8, therefore [0, 168]

    pub mode: StatMode, // (me) Might be desynced from the mode in the STAT register?

    // (me) Registers that behave as if they were delayed 1 T-Cycle.
    last_ly: u8,
    last_lyc: u8,
    last_bgp: Palette,
    last_wx: u8,
    last_lcdc: LcdControl,

    pending_write_stat: PendingWrite,

    // (me) TODO: Different to DocBoy's FillQueue and Queue, ensure this functions the same.
    // (me) TODO: Also, this is using my generic Pixel rather than BgPixel or ObjPixel.
    bg_fifo: VecDeque<BgPixel>,
    obj_fifo: VecDeque<ObjPixel>,

    oam_entries: [Vec<OamScanEntry>; 168],

    pixel_slice_fetcher_push_enabled: bool,
    pending_bg_fifo_fill: bool,

    is_fetching_sprite: bool,

    is_glitched_line_0: bool,
    glitched_line_0_hblank_delay: u8, // [0, 2]

    vblank_last_line_stat_mode_hblank_glitch: bool,

    reg_oam: OamBusWord,

    oam_scan: OamScan,

    pixel_transfer: PixelTransfer,

    w: Window,

    bwf: Bwf,

    wf: Wf,

    of: ObjPrefetcher,

    psf: PixelSliceFetcher,

    // Only public for debugging reasons.
    pub vram: VramBus,
    pub oam: OamBus,
    dma_controller: Dma,

    pub lcd: Lcd,
    pub interrupts: u8,

    pub cycles: u64,
}

impl Ppu {
    fn exec_tick_selector(&mut self) {
        match &self.tick_selector {
            TickSelector::OamScanEven => {
                assert_eq!(self.dots % 2, 0);
                assert!(self.dots <= 76);
                assert!(
                    self.oam.is_acquired_by_this() || self.dots == 76, /* oam bus seems released this cycle */
                );

                // Flush the read request for the next OAM entry.
                self.oam_scan_flush_read_request();

                self.dots += 1;
                if self.dots == 77 {
                    self.tick_selector = TickSelector::OamScan77;
                } else {
                    self.tick_selector = TickSelector::OamScanOdd;
                }
            }

            TickSelector::OamScanOdd => {
                assert_eq!(self.dots % 2, 1);
                assert!(self.dots <= 76);
                assert!(self.oam.is_acquired_by_this());

                // Submit a read request to read two bytes from OAM (Y and X) for the next OAM entry.
                self.oam_scan_read_request();

                if self.dots == 75 {
                    // On DMG, OAM bus seems to be released (i.e. writes to OAM works normally) just for this cycle
                    // [mooneye/lcdon_write_timing]
                    self.oam.release();
                }

                self.dots += 1;

                self.tick_selector = TickSelector::OamScanEven;
            }

            TickSelector::OamScan77 => {
                assert_eq!(self.dots, 77);

                // On DMG, OAM bus is re-acquired this cycle.
                // (On CGB it remains acquired).
                // [mooneye/lcdon_write_timing]
                self.oam.acquire();

                // VRAM bus is acquired one cycle before STAT is updated
                // [mooneye/lcdon_timing]
                self.vram.acquire();

                self.dots = 78;

                self.tick_selector = TickSelector::OamScanDone;
            }

            TickSelector::OamScanDone => {
                assert!(self.dots >= 78);

                self.dots += 1;
                if self.dots == 79 {
                    // STAT Mode is updated to Pixel Transfer one dot earlier it actually comes in.
                    self.mode = StatMode::PixelTransfer;
                } else {
                    assert_eq!(self.dots, 80);
                    self.enter_pixel_transfer();
                }
            }

            TickSelector::OamScanAfterTurnOn => {
                assert!(self.dots < 78);
                assert!(!self.oam.is_acquired_by_this());

                // First OAM Scan after PPU turn on does nothing.

                self.dots += 1;
                if self.dots == 78 {
                    self.tick_selector = TickSelector::OamScanAfterTurnOn78;
                }
            }

            TickSelector::OamScanAfterTurnOn78 => {
                assert_eq!(self.dots, 78);

                // Mode is updated to Pixel Transfer one dot earlier it actually comes in.
                assert_matches!(self.mode, StatMode::OamScan);
                self.mode = StatMode::PixelTransfer;

                self.tick_selector = TickSelector::OamScanAfterTurnOn79;

                self.dots = 79;
            }

            TickSelector::OamScanAfterTurnOn79 => {
                assert_eq!(self.dots, 79);

                self.dots = 80;

                self.enter_pixel_transfer();
            }

            TickSelector::PixelTransferDummyLx0 => {
                assert_eq!(self.lx, 0);
                assert!(!self.w.active);
                assert!(self.oam.is_acquired_by_this());
                assert!(self.vram.is_acquired_by_this());

                self.dots += 1;
                if self.dots == 83 {
                    // The first tile fetch is used only to make the initial SCX % 8
                    // alignment possible, but this data will be thrown away in any case.
                    // So filling this with junk is not a problem (even for window with WX=0).
                    // (me) TODO: Is this equivalent?
                    /*self.bg_fifo.fill();*/
                    self.bg_fifo = VecDeque::from(
                        [BgPixel {
                            color_index: ColorIndex::from(0),
                        }; 8],
                    );

                    // Initial SCX is not read after the beginning of Pixel Transfer.
                    // It is read some T-cycles after: around here, after the first BG fetch.
                    // (TODO: verify precise T-Cycle timing).
                    // [mealybug/m3_scx_low_3_bits]
                    self.pixel_transfer.initial_scx.to_discard = self.registers.scx % 8;

                    if self.pixel_transfer.initial_scx.to_discard > 0 {
                        self.pixel_transfer.initial_scx.discarded = 0;

                        // When SCX % 8 is > 0, window can be activated immediately before BG.
                        self.check_window_activation();

                        self.tick_selector = if self.w.activating {
                            TickSelector::PixelTransferDiscardLx0Wx0Scx
                        } else {
                            TickSelector::PixelTransferDiscardLx0
                        };
                    } else {
                        self.tick_selector = TickSelector::PixelTransferLx0;
                    }
                }
            }

            TickSelector::PixelTransferDiscardLx0 => {
                assert_eq!(self.lx, 0);
                assert!(!self.w.activating);
                assert!(self.pixel_transfer.initial_scx.to_discard < 8);
                assert!(
                    self.pixel_transfer.initial_scx.discarded
                        < self.pixel_transfer.initial_scx.to_discard
                );
                assert!(self.oam.is_acquired_by_this());
                assert!(self.vram.is_acquired_by_this());

                self.handle_pending_bg_fifo_fill();

                // The first SCX % 8 of a background/window tile are simply discarded.
                // Note that LX is not incremented in this case: this lets the OBJ align with the BG.
                if self.is_bg_fifo_ready_to_be_popped() {
                    self.bg_fifo.pop_front();

                    self.pixel_transfer.initial_scx.discarded += 1;
                    if self.pixel_transfer.initial_scx.discarded
                        == self.pixel_transfer.initial_scx.to_discard
                    {
                        // All the SCX % 8 pixels have been discarded.
                        self.tick_selector = TickSelector::PixelTransferLx0;
                    }
                }

                self.tick_fetcher();

                self.handle_pixel_slice_fetcher_push();

                self.dots += 1;
            }

            TickSelector::PixelTransferLx0 => {
                assert!(self.lx < 8);
                assert!(
                    self.pixel_transfer.initial_scx.to_discard == 0
                        || self.pixel_transfer.initial_scx.discarded
                            == self.pixel_transfer.initial_scx.to_discard
                );
                assert!(self.oam.is_acquired_by_this());
                assert!(self.vram.is_acquired_by_this());

                self.handle_pending_window_activation();

                self.handle_pending_bg_fifo_fill();

                let mut inc_lx = false;

                // For LX € [0, 8) just pop the pixels but do not push them to LCD
                if self.is_bg_fifo_ready_to_be_popped() {
                    self.bg_fifo.pop_front();

                    if !self.obj_fifo.is_empty() {
                        self.obj_fifo.pop_front();
                    }

                    inc_lx = true;

                    if self.lx + 1 == 8 {
                        self.tick_selector = TickSelector::PixelTransferLx8;
                    }

                    self.check_window_activation();
                }

                self.tick_fetcher();

                self.handle_pixel_slice_fetcher_push();

                if inc_lx {
                    self.increase_lx();
                }

                self.dots += 1;
            }

            TickSelector::PixelTransferLx8 => {
                assert!(self.lx >= 8);
                assert!(self.oam.is_acquired_by_this());
                assert!(self.vram.is_acquired_by_this());

                self.handle_pending_window_activation();

                self.handle_pending_bg_fifo_fill();

                let mut inc_lx = false;

                // Push a new pixel to the LCD if the BG fifo contains
                // some pixels and it's not blocked by a sprite fetch
                if self.is_bg_fifo_ready_to_be_popped() {
                    const NO_COLOR: u8 = 4;
                    let mut color = NO_COLOR;

                    // Pop out a pixel from BG fifo
                    let bg_pixel = self.bg_fifo.pop_front().unwrap();

                    // On DMG, it seems that there is a 1 T-cycle delay between the real LCDC
                    // and the LCDC the PPU sees, both for LCDC.OBJ_ENABLE and LCDC.BG_WIN_ENABLE.
                    // LX == 8 seems to be an exception to this rule.
                    // [mealybug/m3_lcdc_bg_en_change, mealybug/m3_lcdc_obj_en_change].
                    // Verified: LX == 8 is not a special case on CGB.
                    let lcdc_ = if self.lx == 8 {
                        self.registers.lcdc
                    } else {
                        self.last_lcdc
                    };

                    if !self.obj_fifo.is_empty() {
                        let obj_pixel = self.obj_fifo.pop_front().unwrap();

                        // Take OBJ pixel instead of the BG pixel only if all are satisfied:
                        // - LCDC.OBJ_ENABLE is 1
                        // - OBJ pixel is opaque
                        // - either one of these is satisfied:
                        //   > the BG color is 0
                        //   > LCDC.BG_WIN_ENABLE is disabled
                        //   > BG_OVER_OBJ is disabled [and BG priority is disabled as well, in CGB mode]
                        let show_obj = lcdc_.obj_enabled()
                            && is_obj_opaque(obj_pixel.color_index.into_bits())
                            && (!lcdc_.bg_and_window_enabled()
                                || bg_pixel.color_index.into_bits() == 0
                                || (!Attributes::from_bits(obj_pixel.attributes).priority()));

                        if show_obj {
                            // Resolve OBJ color against palette.
                            color = Self::resolve_color(
                                obj_pixel.color_index.into_bits(),
                                if Attributes::from_bits(obj_pixel.attributes).palette() {
                                    self.registers.obp1.into_bits()
                                } else {
                                    self.registers.obp0.into_bits()
                                },
                            );
                        }
                    }

                    if color == NO_COLOR {
                        // Resolve BG color against palette.
                        // On DMG there is 1 T-cycle delay between BGP and the BGP value the PPU sees.
                        // During this T-Cycle, the PPU sees the last BGP ORed with the new BGP.
                        // Verified: it does not happen in CGB in DMG Mode.
                        // [mealybug/m3_bgp_change]
                        let bgp_: u8 = u8::from(self.registers.bgp) | u8::from(self.last_bgp);
                        color = if lcdc_.bg_and_window_enabled() {
                            Self::resolve_color(bg_pixel.color_index.into_bits(), bgp_)
                        } else {
                            0
                        };
                    }

                    assert!(color < NUMBER_OF_COLORS);

                    self.lcd.push_pixel(color);

                    inc_lx = true;

                    if self.lx + 1 == 168 {
                        self.increase_lx();
                        self.dots += 1;
                        self.enter_hblank();
                        return;
                    }

                    self.check_window_activation();
                }

                self.tick_fetcher();

                self.handle_pixel_slice_fetcher_push();

                if inc_lx {
                    self.increase_lx();
                }

                self.dots += 1;
            }

            TickSelector::Hblank => {
                assert_eq!(self.lx, 168);
                assert!(self.registers.ly < 143);

                self.dots += 1;
                if self.dots == 452 {
                    self.tick_selector = TickSelector::Hblank452;
                }
            }

            TickSelector::Hblank452 => {
                assert_eq!(self.dots, 452);

                // Eventually raise OAM interrupt
                self.update_stat_irq_for_oam_mode();

                self.begin_increase_ly();

                self.dots = 453;

                self.tick_selector = TickSelector::Hblank453;
            }

            TickSelector::Hblank453 => {
                assert_eq!(self.dots, 453);

                // On DMG, OAM bus is acquired here.
                self.oam.acquire();

                self.reset_oam_scan_entries();

                // It seems that the first OAM entry is read here, at dot 453, before the beginning of OAM Scan.
                self.oam_scan_read_request();

                // LYC_EQ_LY IRQ is disabled for dot 453.
                assert!(self.enable_lyc_eq_ly_irq);
                self.enable_lyc_eq_ly_irq = false;

                self.end_increase_ly();

                self.dots = 454;

                self.tick_selector = TickSelector::Hblank454;
            }

            TickSelector::Hblank454 => {
                assert_eq!(self.dots, 454);

                // Flush the read request for the first OAM entry.
                self.oam_scan_flush_read_request();

                // Enable LYC_EQ_LY IRQ again.
                assert!(!self.enable_lyc_eq_ly_irq);
                self.enable_lyc_eq_ly_irq = true;

                self.dots = 455;

                self.tick_selector = TickSelector::Hblank455;

                // STAT Mode is updated to OAM one dot earlier it actually comes in.
                self.mode = StatMode::OamScan;
            }

            TickSelector::Hblank455 => {
                assert_eq!(self.dots, 455);

                self.oam_scan_read_request();

                self.dots = 0;

                self.enter_oam_scan();
            }

            TickSelector::HblankLastLine => {
                assert_eq!(self.lx, 168);
                assert_eq!(self.registers.ly, 143);

                self.dots += 1;
                if self.dots == 453 {
                    // Eventually raise OAM interrupt

                    // It seems that last_stat_irq is not reset by this attempt to raise an interrupt.
                    // (e.g. even if LY=LYC, LYC_EQ_LY STAT interrupt does not happen for the next line).
                    // TODO: investigate further: seems strange.
                    self.update_stat_irq_for_oam_mode_do_not_clear_last_stat_irq();

                    self.begin_increase_ly();

                    self.tick_selector = TickSelector::HblankLastLine453;
                }
            }

            TickSelector::HblankLastLine453 => {
                assert_eq!(self.dots, 453);

                // LYC_EQ_LY IRQ is disabled for dot 453.
                assert!(self.enable_lyc_eq_ly_irq);
                self.enable_lyc_eq_ly_irq = false;

                self.end_increase_ly();

                self.dots = 454;

                self.tick_selector = TickSelector::HblankLastLine454;
            }

            TickSelector::HblankLastLine454 => {
                assert_eq!(self.dots, 454);

                // Enable LYC_EQ_LY IRQ again.
                assert!(!self.enable_lyc_eq_ly_irq);
                self.enable_lyc_eq_ly_irq = true;

                self.dots = 455;

                self.mode = StatMode::VBlank;

                self.tick_selector = TickSelector::HblankLastLine455;
            }

            TickSelector::HblankLastLine455 => {
                assert_eq!(self.dots, 455);

                self.dots = 0;

                self.enter_vblank();
            }

            TickSelector::HblankFirstLineAfterTurnOn => {
                assert!(self.is_glitched_line_0);
                assert_matches!(self.mode, StatMode::PixelTransfer);
                assert_eq!(self.registers.ly, 0);

                self.dots += 1;
                self.glitched_line_0_hblank_delay += 1;

                if self.glitched_line_0_hblank_delay == 1 {
                    // VRAM and OAM bus are released 1 dot before mode is updated.
                    self.vram.release();
                    self.oam.release();
                } else if self.glitched_line_0_hblank_delay == 2 {
                    // STAT is updated to HBlank mode 2 dots later the first line PPU is turned on.
                    self.mode = StatMode::HBlank;

                    // TODO: is HDMA resume done here?

                    self.tick_selector = TickSelector::Hblank;

                    // At the moment this flag is not necessary for anything else: reset this.
                    self.is_glitched_line_0 = false;
                }
            }

            TickSelector::Vblank => {
                assert!(self.registers.ly >= 144 && self.registers.ly < 154);

                self.dots += 1;
                if self.dots == 453 {
                    self.begin_increase_ly();

                    self.tick_selector = TickSelector::Vblank453;
                }
            }

            TickSelector::Vblank453 => {
                assert!(self.registers.ly >= 144 && self.registers.ly < 154);
                assert_eq!(self.dots, 453);

                self.dots = 454;

                self.end_increase_ly();

                // LYC_EQ_LY IRQ is disabled for dot 454.
                assert!(self.enable_lyc_eq_ly_irq);
                self.enable_lyc_eq_ly_irq = false;

                self.tick_selector = TickSelector::Vblank454;
            }

            TickSelector::Vblank454 => {
                assert!(self.registers.ly >= 144 && self.registers.ly < 154);
                assert_eq!(self.dots, 454);

                self.dots = 455;

                // Enable LYC_EQ_LY IRQ again.
                assert!(!self.enable_lyc_eq_ly_irq);
                self.enable_lyc_eq_ly_irq = true;

                self.tick_selector = TickSelector::Vblank455;
            }

            TickSelector::Vblank455 => {
                assert!(self.registers.ly >= 144 && self.registers.ly < 154);
                assert_eq!(self.dots, 455);

                self.dots = 0;

                self.tick_selector = if self.registers.ly == 153 {
                    TickSelector::VblankLastLine
                } else {
                    TickSelector::Vblank
                };
            }

            TickSelector::VblankLastLine => {
                assert_eq!(self.registers.ly, 153);

                self.dots += 1;
                if self.dots == 2 {
                    // on DMG, LY is reset to 0 here
                    self.registers.ly = 0;

                    self.tick_selector = TickSelector::VblankLastLine2;
                }
            }

            TickSelector::VblankLastLine2 => {
                assert_eq!(self.dots, 2);

                self.dots = 3;

                // LYC_EQ_LY IRQ is disabled for dot 2 through 6.
                assert!(self.enable_lyc_eq_ly_irq);
                self.enable_lyc_eq_ly_irq = false;

                self.tick_selector = TickSelector::VblankLastLine3;
            }

            TickSelector::VblankLastLine3 => {
                assert_eq!(self.dots, 3);

                self.dots = 4;

                self.tick_selector = TickSelector::VblankLastLine4;
            }

            TickSelector::VblankLastLine4 => {
                assert_eq!(self.registers.ly, 0);
                assert!(self.dots >= 4);

                self.dots += 1;
                if self.dots == 7 {
                    // Enable LYC_EQ_LY IRQ again.
                    assert!(!self.enable_lyc_eq_ly_irq);
                    self.enable_lyc_eq_ly_irq = true;

                    self.tick_selector = TickSelector::VblankLastLine7;
                }
            }

            TickSelector::VblankLastLine7 => {
                assert_eq!(self.registers.ly, 0);
                assert!(self.dots >= 7);

                self.dots += 1;
                if self.dots == 453 {
                    self.tick_selector = TickSelector::VblankLastLine453;
                }
            }

            TickSelector::VblankLastLine453 => {
                assert_eq!(self.registers.ly, 0);
                assert_eq!(self.dots, 453);

                // OAM bus is acquired here.
                self.oam.acquire();

                self.reset_oam_scan_entries();

                // It seems that the first OAM entry is read here, at dot 453, before the beginning of OAM Scan.
                self.oam_scan_read_request();

                // On DMG, reading STAT the last few cycles of VBlank yields mode HBlank.
                // Nevertheless, this mode change does not cause a STAT interrupt for HBlank mode.
                // Verified: it happens only in DMG, not in CGB DMG mode.
                self.vblank_last_line_stat_mode_hblank_glitch = true;

                // I guess "internal" mode is changed to OAM Scan
                self.mode = StatMode::OamScan;

                self.dots = 454;

                self.tick_selector = TickSelector::VblankLastLine454;
            }

            TickSelector::VblankLastLine454 => {
                assert_eq!(self.registers.ly, 0);
                assert_eq!(self.dots, 454);

                // Flush the read request for the first OAM entry.
                self.oam_scan_flush_read_request();

                self.dots = 455;

                self.tick_selector = TickSelector::VblankLastLine455;
            }

            TickSelector::VblankLastLine455 => {
                assert_eq!(self.registers.ly, 0);
                assert_eq!(self.dots, 455);

                self.oam_scan_read_request();

                self.dots = 0;

                self.enter_new_frame();
            }

            unimplemented => unimplemented!("Tick selector: {unimplemented:?}"),
        }
    }

    // ------- PPU states helpers ---------

    fn enter_oam_scan(&mut self) {
        assert_matches!(self.mode, StatMode::OamScan);

        self.tick_selector = TickSelector::OamScanEven;

        assert!(!self.vram.is_acquired_by_this());
        assert!(self.oam.is_acquired_by_this());
    }

    fn enter_pixel_transfer(&mut self) {
        assert_eq!(self.mode, StatMode::PixelTransfer);
        assert_eq!(self.dots, 80);
        assert!(self.registers.ly < 144);

        // ASSERT_CODE({
        //     ASSERT(oam_scan.count <= 10);
        //     ASSERT(oam_entries_count <= oam_scan.count);
        //
        //     uint8_t count {};
        //     for (uint32_t i = 0; i < array_size(oam_entries); i++) {
        //         count += oam_entries[i].size();
        //     }
        //     ASSERT(count == oam_entries_count);
        // });
        //
        // #ifdef ENABLE_DEBUGGER
        //     timings.oam_scan = dots;
        // #endif

        self.reset_fetcher();

        self.tick_selector = TickSelector::PixelTransferDummyLx0;

        self.vram.acquire();
        self.oam.acquire();

        // (me) TODO: Call this if it ever exists.
        // lcd.reset_row_cursor();
    }

    fn enter_hblank(&mut self) {
        assert_eq!(self.lx, 168);
        assert!(self.registers.ly < 144);

        // clang-format off
        /*ASSERT_CODE({
            // Pixel Transfer Timing.

            // Factors always affecting timing:
            //    REASON                                 | DOTS
            // 1) first dummy fetch                      | 3
            // 2) push first tile (that is discarded)    | 8
            // 3) push 160 pixels to LCD                 | 8 * 20

            // Factors eventually affecting timing:
            //    REASON                                 | DOTS
            // 4) initial SCX % 8 shifting               | SCX % 8
            // 5) each window triggers reset             | 6 * #(win triggers)
            //    the fetcher and takes 6 dots           |
            // 6) WX = 0 and SCX > 0 takes an extra dot  | 1 if WX=0 and SCX > 0

            // 7) from 6 to 11 for sprite fetch          | 6 to 11

            uint16_t lb = 80; // OAM Scan

            // 1) First dummy fetch
            lb += 3;

            // 2) First tile push
            lb += 8;

            // 3) 20 tiles push
            lb += 20 * 8;

            // 4) Initial SCX % 8
            lb += pixel_transfer.initial_scx.to_discard;

            // 5) Window triggers
            uint8_t window_triggers_timing = 6 * w.line_triggers.size();

            // Consider the window activations as part of the LB only on DMG,
            // as in CGB window can be aborted and fetcher restarted if it is
            // disabled during the first fetch: the lower bound can't be guaranteed.
            lb += window_triggers_timing;

            // 6) WX = 0 and SCX > 0
            bool window_triggered_at_wx0 = false;
            for (uint8_t i = 0; i < w.line_triggers.size(); i++) {
                if (w.line_triggers[i] == 0) {
                    window_triggered_at_wx0 = true;
                    break;
                }
            }
            lb += window_triggered_at_wx0 && pixel_transfer.initial_scx.to_discard > 0;

            const uint8_t oam_entries_served_count = oam_entries_count - oam_entries_not_served_count;

            // 7) Sprite fetch
            lb += 6 * oam_entries_served_count /* use served count for LB */;

            uint16_t ub = lb;

            // A precise Upper Bound is difficult to predict due to sprite timing,
            // I'll let test roms verify this precisely.
            // 7) Sprite fetch
            ub += (11 - 6 /* already considered in LB */) * oam_entries_count /* use total count for UB */;

            ASSERT(dots >= lb);
            ASSERT(dots <= ub);
        });*/
        // clang-format on

        /*#ifdef ENABLE_DEBUGGER
            timings.pixel_transfer = dots - timings.oam_scan;
        #endif*/

        if self.is_glitched_line_0 {
            // HBlank mode is delayed by 2 dots the first line PPU is turned on.
            self.tick_selector = TickSelector::HblankFirstLineAfterTurnOn;

            self.glitched_line_0_hblank_delay = 0;

            // VRAM and OAM buses are released the next dot.
        } else {
            self.mode = StatMode::HBlank;

            self.tick_selector = if self.registers.ly == 143 {
                TickSelector::HblankLastLine
            } else {
                TickSelector::Hblank
            };

            self.vram.release();
            self.oam.release();
        }
    }

    fn enter_vblank(&mut self) {
        /*#ifdef ENABLE_DEBUGGER
            timings.hblank = 456 - timings.pixel_transfer;
        #endif*/

        self.tick_selector = TickSelector::Vblank;

        // It seems that the VBlank mode timing is different between DMG and CGB.
        // In CGB, VBlank mode is set 1 dot later.
        // TODO: verify if this delay exists also in DMG mode.
        assert_matches!(self.mode, StatMode::VBlank);

        // (me) TODO: Implement DocBoy's interrupt raising.
        // Raise the VBlank interrupt.
        self.interrupts |= 0b0000_0001;

        assert!(!self.vram.is_acquired_by_this());
        assert!(!self.oam.is_acquired_by_this());
    }

    fn enter_new_frame(&mut self) {
        // Reset window line counter
        // (reset to 255 so that it will go to 0 at the first window trigger).
        self.w.wly = u8::MAX;

        // Reset window activation state
        self.w.active_for_frame = false;

        // End of HBlank mode glitch
        self.vblank_last_line_stat_mode_hblank_glitch = false;

        // We should already be in OAM Scan mode at this point
        assert_matches!(self.mode, StatMode::OamScan);

        self.enter_oam_scan();

        // Eventually raise OAM interrupt
        self.update_stat_irq_for_oam_mode();

        self.lcd.new_frame();
    }

    pub fn tick(&mut self, interrupt_flags: &mut u8) {
        // (me) TODO: Figure out a more idiomatic way to do this
        self.interrupts = *interrupt_flags;

        // Do nothing if PPU is off
        if self.registers.lcdc.enabled() {
            // Tick PPU by one dot
            self.exec_tick_selector();

            // Check for window activation (the state holds for entire frame).
            // The activation conditions are checked every dot,
            // (not only during pixel transfer or at LY == WX).
            // This is also reflected in the fact that window glitches for
            // the rest of the frame by pushing 00 pixels if WX == LX during the fetched
            // push stage if at some point in the entire frame the condition
            // WY = LY was satisfied.
            self.tick_window();

            // Update STAT's LYC_EQ_LY and eventually raise STAT interrupt.
            self.raise_stat_irq();

            // On DMG there is 1 T-cycle delay between BGP and the BGP value the PPU sees.
            // During this T-Cycle, the PPU sees the last BGP ORed with the new one.
            // Therefore, we store the last BGP value here so that we can use (BGP | LAST_BGP)
            // for resolving BG color.
            // [mealybug/m3_bgp_change]
            // Verified: CGB is not affected.
            self.last_bgp = self.registers.bgp;

            // It seems that there is 1 T-cycle delay between WX and the WX value the PPU sees.
            // Therefore, we store the last WX here and we use it for the next T-cycle.
            // [mealybug/m3_wx_5_change]
            self.last_wx = self.registers.wx;

            // On DMG, this is needed for:
            // 1) LCDC.WIN_ENABLE, because it seems that the t-cycle window is turned on
            //    (and it was off), window is activated also for LX == WX + 1, not only for LX == WX.
            //    [mealybug/m3_lcdc_win_en_change_multiple_wx]
            // 2) LCDC.BG_WIN_ENABLE, because it seems that there is a 1 T-cycle delay for this bit
            //    [mealybug/m3_lcdc_bg_en_change]
            // 3) LCDC.OBJ_ENABLE, because it seems that there is a 1 T-cycle delay for this bit
            //    [mealybug/m3_lcdc_obj_en_change]
            // Verified: CGB is not affected (it sees LCDC delayed by 2 T-Cycles by default)
            // On CGB, this is needed for:
            // 1) LCDC.BG_WIN_TILE_DATA selector change glitch.
            //    [mealybug/m3_lcdc_tile_sel_change (DMG mode)]
            self.last_lcdc = self.registers.lcdc;

            // It seems that there is a 1 T-cycle delay for the LY value used for the comparison LYC == LY.
            // This is supported by the fact that for LY = 153, LYC_EQ_LY STAT flag is raised for LYC = 153
            // the very same T-cycle LY is 0 (but was 153 the T-cycle before).
            self.last_ly = self.registers.ly;

            // It seems that there is a 1 T-cycle delay for the LYC value used for the comparison LYC == LY.
            self.last_lyc = self.registers.lyc;

            //#ifdef ENABLE_DEBUGGER
            self.cycles += 1;
            //#endif

            // Writes to PPU registers have delayed effects.
            // This happens mostly on CGB, where some registers are seen with delay of 2 T-Cycles.
            self.tick_pending_write();

            // Update STAT's mode (usually it matches the "internal" PPU mode, but there are few exceptions).
            self.tick_stat();

            assert!(self.dots < 456);
        }

        // (me) TODO: Figure out a more idiomatic way to do this
        *interrupt_flags = self.interrupts;
    }

    // ------- PPU helpers -------

    fn turn_on(&mut self) {
        assert_eq!(self.registers.ly, 0);

        self.last_lyc = self.registers.lyc;

        // STAT's LYC_EQ_LY is updated properly (but interrupt is not raised)
        self.registers.stat.set_coincidence(self.is_lyc_eq_ly());

        // (me) TODO: Call this if it ever exists.
        // lcd.turn_on_ppu();
    }

    fn turn_off(&mut self) {
        self.dots = 0;
        self.registers.ly = 0;
        self.last_ly = 0;

        // Clear oam entries eventually still there
        // (me) TODO!!!
        /*for (uint32_t i = 0; i < array_size(oam_entries); i++) {
            oam_entries[i].clear();
        }*/

        self.reset_fetcher();

        /*
        #ifdef ENABLE_ASSERTS
            oam_entries_count = 0;
            oam_entries_not_served_count = 0;
        #endif

        #ifdef ENABLE_DEBUGGER
            scanline_oam_entries.clear();
        #endif
        */

        // The first line after PPU is turn on behaves differently.
        // STAT's mode remains in HBLANK during OAM Scan, OAM Bus is not acquired,
        // OAM Scan does not check for any sprite and STAT's update for HBLANK is late by 2 T-cycles.
        self.mode = StatMode::OamScan;

        self.tick_selector = TickSelector::OamScanAfterTurnOn;

        self.is_glitched_line_0 = true;
        self.glitched_line_0_hblank_delay = 0;

        self.enable_lyc_eq_ly_irq = true;

        self.vram.release();
        self.oam.release();

        // (me) TODO: Call this if it ever exists.
        // lcd.turn_off_ppu();
    }

    fn is_lyc_eq_ly(&self) -> bool {
        // In addition to the condition (LYC == LY), LYC_EQ_LY IRQ might be disabled for several reasons.
        // Remarkably:
        // * LYC_EQ_LY is always 0 at dot 454
        // * The last scanline (LY = 153 = 0) the LY values differs from what LYC_EQ_LY reads and from the related IRQ.
        // [mooneye/lcdon_timing, daid/ppu_scanline_bgp]
        (self.last_lyc == self.last_ly) && self.enable_lyc_eq_ly_irq
    }

    fn raise_stat_irq(&mut self) {
        // STAT interrupt request is checked every dot (not only during modes or lines transitions).
        // OAM Stat interrupt seems to be an exception to this rule:
        // it is raised only as a consequence of a transition of mode, not always
        // (e.g. manually writing STAT's OAM interrupt flag while in OAM does not raise a request).
        // Note that the interrupt request is done only on raising edge
        // [mooneye/stat_irq_blocking, mooneye/stat_lyc_onoff].
        let lyc_eq_ly = self.is_lyc_eq_ly();

        if self.pending_stat_irq {
            // Actually raise STAT interrupt.

            // (me) TODO: Implement DocBoy's interrupt raising.
            // Raise the STAT interrupt.
            self.interrupts |= 0b0000_0010;
            self.pending_stat_irq = false;
        } else {
            let lyc_eq_ly_irq = self.registers.stat.lyc_int_select() && lyc_eq_ly;

            let hblank_irq =
                self.registers.stat.mode0_int_select() && matches!(self.mode, StatMode::HBlank);

            // In DMG (but not in CGB DMG mode) VBlank interrupt is raised either with VBLANK or OAM STAT's flag set.
            let vblank_irq = (self.registers.stat.mode1_int_select()
                || self.registers.stat.mode2_int_select())
                && matches!(self.mode, StatMode::VBlank);

            // Eventually schedule raise of STAT interrupt.
            self.update_stat_irq(lyc_eq_ly_irq || hblank_irq || vblank_irq);
        }

        // Update STAT's LYC=LY Flag according to the current comparison
        self.registers.stat.set_coincidence(lyc_eq_ly);
    }

    fn tick_pending_write(&mut self) {
        // On DMG, STAT write takes 1 T-Cycle to have effect.
        if self.pending_write_stat.countdown > 0 {
            assert_eq!(self.pending_write_stat.countdown, 1);
            self.pending_write_stat.countdown = 0;
            self.write_stat_real(self.pending_write_stat.value);
        }
    }

    fn tick_stat(&mut self) {
        // Usually, reading from STAT yields the correct "internal" PPU mode.
        // There are a few exceptions, though:
        // 1) For the first line after PPU is turned off, STAT's mode appears as HBlank during OAM Scan.
        // 2) During DMA transfer, STAT's mode appears as HBlank during OAM Scan.
        // 3) On DMG, during the transition between VBlank and OAM Scan, STAT's mode appears as HBlank.
        // Note that the "internal" PPU mode remains the same (e.g. STAT interrupt does not take into account this quirk).
        let force_hblank_mode = matches!(self.mode, StatMode::OamScan)
            && (self.is_glitched_line_0
                || self.dma_controller.is_active()
                || self.vblank_last_line_stat_mode_hblank_glitch);

        self.registers.stat.set_mode(if force_hblank_mode {
            StatMode::HBlank
        } else {
            self.mode
        });

        // The difference between stat_mode and stat.mode is subtle:
        // * stat.mode contains the "unglitched" STAT mode (as seen by HDMA, for example).
        // * stat_mode contains the mode that is read by reading STAT (FF41).
        // These two are always the same, except on CGB double speed mode,
        // where HBlank seems to take 1 extra T-Cycle to be visible through STAT's read.
    }

    fn update_stat_irq(&mut self, irq: bool) {
        // Raise STAT interrupt request only on rising edge.
        // It seems that STAT interrupt is triggered with a delay of 1 T-Cycle.
        self.pending_stat_irq = !self.last_stat_irq & irq;
        self.last_stat_irq = irq;
    }

    fn update_stat_irq_for_oam_mode(&mut self) {
        assert!(self.enable_lyc_eq_ly_irq);
        assert_eq!(self.last_ly, self.registers.ly);

        // OAM mode interrupt is not checked every dot: it is checked only here during mode transition.
        // Furthermore, it seems that having a pending LYC_EQ_LY signal high prevents the STAT IRQ to go low.
        // [daid/ppu_scanline_bgp]
        let lyc_eq_ly_irq = self.registers.stat.lyc_int_select() && (self.last_lyc == self.last_ly);
        let lyc_eq_next_ly_irq =
            self.registers.stat.lyc_int_select() && (self.last_lyc == self.last_ly + 1);
        let irq = self.registers.stat.mode2_int_select() || lyc_eq_ly_irq;

        self.pending_stat_irq = !self.last_stat_irq & irq;

        // Actually, from the tests it seems that the only case in which the STAT IRQ is reset
        // (and consequently there's an opportunity to trigger an interrupt on raising edge)
        // is when LY_EQ_LYC is true for the next LY.
        // TODO: This is bizarre by the way, find a more reasonable way to represent this oddity.
        if lyc_eq_next_ly_irq {
            self.last_stat_irq = irq;
        }
    }

    fn update_stat_irq_for_oam_mode_do_not_clear_last_stat_irq(&mut self) {
        assert!(self.enable_lyc_eq_ly_irq);
        assert_eq!(self.last_ly, self.registers.ly);

        let lyc_eq_ly_irq = self.registers.stat.coincidence() && (self.last_lyc == self.last_ly);
        let irq = self.registers.stat.mode2_int_select() || lyc_eq_ly_irq;
        self.pending_stat_irq = !self.last_stat_irq & irq;
    }

    fn begin_increase_ly(&self) {
        assert!(self.registers.ly < 153);
    }

    fn end_increase_ly(&mut self) {
        self.registers.ly += 1;
    }

    fn write_stat_real(&mut self, value: u8) {
        let new_stat = LcdStatus::from_bits(value);

        self.registers
            .stat
            .set_lyc_int_select(new_stat.lyc_int_select());
        self.registers
            .stat
            .set_mode2_int_select(new_stat.mode2_int_select());
        self.registers
            .stat
            .set_mode1_int_select(new_stat.mode1_int_select());
        self.registers
            .stat
            .set_mode0_int_select(new_stat.mode0_int_select());
    }

    fn tick_window(&mut self) {
        // Window is considered active for the rest of the frame
        // if at some point in it happens that window is enabled while LY matches WY.
        // Note that this does not mean that window will always be rendered:
        // the WX == LX condition will be checked again during pixel transfer
        // (on the other hand WY is not checked again).
        let ly = self.registers.ly;
        self.w.active_for_frame = self.w.active_for_frame
            || (self.registers.lcdc.window_enabled() && ly == self.registers.wy);
    }

    fn tick_fetcher(&mut self) {
        match &self.fetcher_tick_selector {
            FetcherTickSelector::BgWinPrefetcherGetTile0 => {
                assert!(!self.is_fetching_sprite);

                // Check whether fetch the tile for the window or for the BG
                if self.w.active {
                    if self.registers.lcdc.window_enabled()
                    /* TODO: other conditions checked? WY?*/
                    {
                        // Proceed to fetch window
                        self.win_prefetcher_get_tile_0();
                        return;
                    }

                    // Abort window fetch and proceed with BG fetch
                    self.w.active = false;
                }

                self.bg_prefetcher_get_tile_0();
            }

            FetcherTickSelector::BgPrefetcherGetTile1 => self.bg_prefetcher_get_tile_1(),

            FetcherTickSelector::BgPixelSliceFetcherGetTileDataLow0 => {
                self.bg_pixel_slice_fetcher_get_tile_data_low_0();
            }

            FetcherTickSelector::BgPixelSliceFetcherGetTileDataLow1 => {
                self.bg_pixel_slice_fetcher_get_tile_data_low_1();
            }

            FetcherTickSelector::BgPixelSliceFetcherGetTileDataHigh0 => {
                self.bg_pixel_slice_fetcher_get_tile_data_high_0();
            }

            FetcherTickSelector::BgPixelSliceFetcherGetTileDataHigh1 => {
                self.bgwin_pixel_slice_fetcher_get_tile_data_high_1();
            }

            FetcherTickSelector::WinPrefetcherGetTile1 => self.win_prefetcher_get_tile_1(),

            FetcherTickSelector::WinPixelSliceFetcherGetTileDataLow0 => {
                assert!(!self.is_fetching_sprite);

                // If the window is turned off, the fetcher switches back to the BG fetcher.
                if !self.registers.lcdc.window_enabled() {
                    self.bg_pixel_slice_fetcher_get_tile_data_low_0();
                    return;
                }

                // Note that fetcher determinate the tile data address to read both in
                // GetTileDataLow and GetTileDataHigh just before access it from VRAM.
                // Therefore, changes to (WY or?) BG_WIN_TILE_DATA during these phases may
                // have bitplane desync effects
                // (e.g. read the low byte from a tile and the high byte from a different one).
                // [mealybug/m3_lcdc_tile_sel_win_change]
                self.setup_win_pixel_slice_fetcher_tile_data_address();

                {
                    // Read tile data from VRAM (standard case).
                    self.read_bgwin_tile_data_low();
                }

                self.fetcher_tick_selector =
                    FetcherTickSelector::WinPixelSliceFetcherGetTileDataLow1;
            }

            FetcherTickSelector::WinPixelSliceFetcherGetTileDataLow1 => {
                assert!(!self.is_fetching_sprite);

                // If the window is turned off, the fetcher switches back to the BG fetcher.
                if !self.registers.lcdc.window_enabled() {
                    self.bg_pixel_slice_fetcher_get_tile_data_low_1();
                    return;
                }

                self.fetcher_tick_selector =
                    FetcherTickSelector::WinPixelSliceFetcherGetTileDataHigh0;
            }

            FetcherTickSelector::WinPixelSliceFetcherGetTileDataHigh0 => {
                assert!(!self.is_fetching_sprite);

                // If the window is turned off, the fetcher switches back to the BG fetcher.
                if !self.registers.lcdc.window_enabled() {
                    self.bg_pixel_slice_fetcher_get_tile_data_high_0();
                    return;
                }

                // Note that fetcher determinate the tile data address to read both in
                // GetTileDataLow and GetTileDataHigh just before access it from VRAM.
                // Therefore, changes to (WY or?) BG_WIN_TILE_DATA during these phases may
                // have bitplane desync effects
                // (e.g. read the low byte from a tile and the high byte from a different one).
                // [mealybug/m3_lcdc_tile_sel_win_change]
                self.setup_win_pixel_slice_fetcher_tile_data_address();

                {
                    // Read tile data from VRAM (standard case).
                    self.read_bgwin_tile_data_high();
                }

                self.fetcher_tick_selector =
                    FetcherTickSelector::WinPixelSliceFetcherGetTileDataHigh1;
            }

            FetcherTickSelector::WinPixelSliceFetcherGetTileDataHigh1 => {
                self.bgwin_pixel_slice_fetcher_get_tile_data_high_1();
            }

            FetcherTickSelector::ObjPrefetcherGetTile0 => self.obj_prefetcher_get_tile_0(),

            FetcherTickSelector::ObjPrefetcherGetTile1 => {
                assert!(self.is_fetching_sprite);

                // TODO: figure out exact timing of read request and read flush for obj prefetcher.
                self.reg_oam = self.oam.flush_read_word_request();

                self.of.tile_number = self.reg_oam.a;
                self.of.attributes = self.reg_oam.b;

                {
                    // The lower nibble of attributes is used only in CGB mode.
                    self.of.attributes &= 0xF0;
                }

                self.fetcher_tick_selector =
                    FetcherTickSelector::ObjPixelSliceFetcherGetTileDataLow0;
            }

            FetcherTickSelector::ObjPixelSliceFetcherGetTileDataLow0 => {
                assert!(self.is_fetching_sprite);
                assert!(!self.bg_fifo.is_empty());

                self.fetcher_tick_selector =
                    FetcherTickSelector::ObjPixelSliceFetcherGetTileDataLow1;
            }

            FetcherTickSelector::ObjPixelSliceFetcherGetTileDataLow1 => {
                assert!(self.is_fetching_sprite);
                assert!(!self.bg_fifo.is_empty());

                // Note that fetcher determinate the tile data address to read both in
                // GetTileDataLow and GetTileDataHigh just before access it from VRAM.
                // Therefore, changes to OBJ_SIZE during these phases may have bitplane
                // desync effects.
                // (e.g. read the low byte from a tile and the high byte from a different one).
                // [mealybug/m3_lcdc_obj_size_change, mealybug/m3_lcdc_obj_size_change_scx]
                self.setup_obj_pixel_slice_fetcher_tile_data_address();

                // Read tile data from VRAM.
                self.read_obj_tile_data_low();

                self.fetcher_tick_selector =
                    FetcherTickSelector::ObjPixelSliceFetcherGetTileDataHigh0;
            }

            FetcherTickSelector::ObjPixelSliceFetcherGetTileDataHigh0 => {
                assert!(self.is_fetching_sprite);
                assert!(!self.bg_fifo.is_empty());

                self.fetcher_tick_selector =
                    FetcherTickSelector::ObjPixelSliceFetcherGetTileDataHigh1AndMergeWithObjFifo;
            }

            FetcherTickSelector::ObjPixelSliceFetcherGetTileDataHigh1AndMergeWithObjFifo => {
                assert!(self.is_fetching_sprite);
                assert!(!self.bg_fifo.is_empty());

                // Note that fetcher determinate the tile data address to read both in
                // GetTileDataLow and GetTileDataHigh just before access it from VRAM.
                // Therefore, changes to OBJ_SIZE during these phases may have bitplane
                // desync effects.
                // (e.g. read the low byte from a tile and the high byte from a different one).
                // [mealybug/m3_lcdc_obj_size_change, mealybug/m3_lcdc_obj_size_change_scx]
                self.setup_obj_pixel_slice_fetcher_tile_data_address();

                // Read tile data from VRAM.
                self.read_obj_tile_data_high();

                // (me) TODO: use a struct for attributes so I can get the X_FLIP easier.
                let obj_pixels_colors: Vec<ColorIndex> = if self.of.attributes & 0b0010_0000 > 0 {
                    (0..8)
                        .map(|nth_bit| {
                            ColorIndex::new()
                                .with_low((self.psf.tile_data_low >> nth_bit) & 1 == 1)
                                .with_high((self.psf.tile_data_high >> nth_bit) & 1 == 1)
                        })
                        .collect()
                } else {
                    (0..8)
                        .rev()
                        .map(|nth_bit| {
                            ColorIndex::new()
                                .with_low((self.psf.tile_data_low >> nth_bit) & 1 == 1)
                                .with_high((self.psf.tile_data_high >> nth_bit) & 1 == 1)
                        })
                        .collect()
                };

                let obj_pixels: Vec<ObjPixel> = obj_pixels_colors
                    .iter()
                    .map(|&color_index| ObjPixel {
                        color_index,
                        attributes: self.of.attributes,
                        number: self.of.entry.number,
                        x: self.lx,
                    })
                    .collect();

                // Handle sprite-to-sprite conflicts by merging the new obj pixels with
                // the pixels already in the obj fifo
                // "The smaller the X coordinate, the higher the priority."
                // "When X coordinates are identical, the object located first in OAM has higher priority."

                let obj_fifo_size = self.obj_fifo.len();
                let mut i = 0;

                // Handle conflict between the new and the old obj pixels
                while i < obj_fifo_size {
                    let fifo_obj_pixel = self.obj_fifo[i];
                    let obj_pixel = obj_pixels[i];

                    assert!(obj_pixel.x >= fifo_obj_pixel.x);

                    // Overwrite pixel in fifo with pixel in sprite if:
                    // 1. Pixel in sprite is opaque and pixel in fifo is transparent
                    // 2. If both pixels are opaque, the rule depend on the operating mode:
                    //    DMG, or in CGB if OPRI priority bit is 1 (i.e. DMG mode):
                    //      > sprite pixel has lower x coordinate, or, if x are identical, it is located in OAM first
                    //    CGB
                    //      > sprite pixel is located in OAM first
                    // Note: changes to OPRI out of boot rom has no effect: therefore we use the cached obj_priority_mode,
                    // that is the priority mode that was set when boot rom got locked.
                    let overwrite_obj_pixel = (is_obj_opaque(obj_pixel.color_index.into_bits())
                        && !is_obj_opaque(fifo_obj_pixel.color_index.into_bits()))
                        || ((is_obj_opaque(obj_pixel.color_index.into_bits())
                            && is_obj_opaque(fifo_obj_pixel.color_index.into_bits()))
                            && (obj_pixel.x == fifo_obj_pixel.x
                                && obj_pixel.number < fifo_obj_pixel.number));

                    if overwrite_obj_pixel {
                        self.obj_fifo[i] = obj_pixel;
                    }

                    i += 1;
                }

                // Push the remaining obj pixels
                while i < 8 {
                    self.obj_fifo.push_back(obj_pixels[i]);
                    i += 1;
                }

                assert_eq!(self.obj_fifo.len(), 8);

                if self.is_obj_ready_to_be_fetched() {
                    // Still oam entries hit to be served for this x: set up the fetcher
                    // for another obj fetch
                    self.of.entry = self.oam_entries[self.lx as usize].pop().unwrap(); // (me) TODO: Is this the same?
                    self.fetcher_tick_selector = FetcherTickSelector::ObjPrefetcherGetTile0;
                } else {
                    // No more oam entries to serve for this x: set up to fetcher with
                    // the cached tile data that has been interrupted by this obj fetch.
                    if self.bwf.interrupted_fetch.has_data {
                        self.restore_bg_win_fetch();
                    }

                    // Not fetching sprite anymore.
                    // Implicitly allow pixel slice fetcher to push to bg fifo as well.
                    self.is_fetching_sprite = false;

                    self.fetcher_tick_selector = FetcherTickSelector::PixelSliceFetcherIdle;
                }
            }

            FetcherTickSelector::PixelSliceFetcherIdle => {} // Nop.

            selector => unimplemented!("Fetcher: {selector:?}"),
        }
    }

    fn reset_fetcher(&mut self) {
        self.lx = 0;
        self.bg_fifo.clear();
        self.obj_fifo.clear();
        self.pixel_slice_fetcher_push_enabled = false;
        self.pending_bg_fifo_fill = false;
        self.is_fetching_sprite = false;

        self.w.activating = false;
        self.w.active = false;
        self.w.just_activated = false;
        // #if defined(ENABLE_DEBUGGER) || defined(ENABLE_ASSERTS)
        //     w.line_triggers.clear();
        // #endif
        self.bwf.lx = 0;
        self.bwf.tile_number = 0;
        self.bwf.interrupted_fetch.has_data = false;
        self.wf.tilemap_x = 0;
        self.fetcher_tick_selector = FetcherTickSelector::BgWinPrefetcherGetTile0;
    }

    fn resolve_color(color_index: u8, palette: u8) -> u8 {
        assert!(color_index < NUMBER_OF_COLOR_INDEXES);
        (palette >> (BITS_PER_PIXEL * color_index)) & 0b0000_0011
    }

    fn increase_lx(&mut self) {
        /*
            ASSERT(oam_entries_count >= oam_entries[lx].size());
        #ifdef ENABLE_ASSERTS
            oam_entries_not_served_count += oam_entries[lx].size(); // update with the real served oam entries count.
        #endif
            ASSERT(oam_entries_not_served_count <= oam_entries_count);
            */

        // Clear oam entries of current LX (it might contain OBJs not served).
        self.oam_entries[self.lx as usize].clear();

        // Increase LX.
        self.lx += 1;
    }

    fn is_bg_fifo_ready_to_be_popped(&mut self) -> bool {
        // The condition for which the bg fifo can be popped are:
        // - the bg fifo is not empty
        // - the fetcher is not fetching a sprite
        // - there are no more oam entries for this LX to be fetched or obj are disabled in LCDC
        !self.bg_fifo.is_empty()
            && !self.is_fetching_sprite
            && (self.oam_entries[self.lx as usize].is_empty() || !self.registers.lcdc.obj_enabled())
    }

    fn is_obj_ready_to_be_fetched(&mut self) -> bool {
        // The condition for which a obj fetch can be served are:
        // - there is at least a pending OAM entry for the current LX
        // - obj are enabled in LCDC
        !self.oam_entries[self.lx as usize].is_empty() && self.registers.lcdc.obj_enabled()
    }

    fn fill_bg_fifo(&mut self) {
        // (me) TODO: is this equivalent?
        /*bg_fifo.fill(&TILE_ROW_DATA_TO_ROW_PIXELS[concat(psf.tile_data_high, psf.tile_data_low)]);*/
        for nth_bit in (0..8).rev() {
            let pixel = BgPixel {
                color_index: ColorIndex::new()
                    .with_low((self.psf.tile_data_low >> nth_bit) & 1 == 1)
                    .with_high((self.psf.tile_data_high >> nth_bit) & 1 == 1),
            };

            self.bg_fifo.push_back(pixel);
        }
    }

    fn handle_pixel_slice_fetcher_push(&mut self) {
        // Push can't happen while we're fetching sprites.
        if self.pixel_slice_fetcher_push_enabled && !self.is_fetching_sprite {
            // clang-format off
            /*
             * As far as I understand, there are 4 possible cases:
             *
             * [can_push_to_bg_fifo] | [is_obj_ready_to_be_fetched]
             * ---------------------------------------------------------
             * bg_fifo.is_empty()    | oam_entries[lx].is_not_empty() &&
             *                       | lcdc.obj_enable
             * ---------------------------------------------------------
             *        0              |           0              | wait (nop)
             *        0              |           1              | cache bg fetch and start obj prefetcher (tick now)
             *        1              |           0              | push to bg fifo and prepare for bg/win prefetcher (tick next dot)
             *        1              |           1              | push to bg fifo and start obj prefetcher (tick now)
             */
            // clang-format on
            // The pixels can be pushed only if the bg fifo is empty,
            // otherwise wait in push state until bg fifo is emptied
            let can_push_to_bg_fifo = self.bg_fifo.is_empty();
            if can_push_to_bg_fifo {
                // If window activation conditions were met in the frame, then a
                // glitch can occur: if this push stage happens when LX == WX,
                // then a 00 pixel is pushed into the bg fifo instead of the fetched tile.
                // Therefore, the push of the tile that was about to happen is postponed by 1 dot.
                // The first window tile after the window activation seems to be an exception.
                // Verified: this happens also on CGB, although the conditions that make
                // this happen are slightly different. In particular, on CGB the glitch seems to
                // happen only if we are fetching a window tile right now.
                if self.w.active_for_frame && self.lx == self.registers.wx && !self.w.just_activated
                {
                    self.bg_fifo.push_back(BgPixel {
                        color_index: ColorIndex::from(0),
                    });
                    return;
                }

                // Push pixels into bg fifo.
                self.pending_bg_fifo_fill = true;

                // Disable pixel slice fetcher push phase.
                self.disable_pixel_slice_fetcher_push();

                self.fetcher_tick_selector = FetcherTickSelector::BgWinPrefetcherGetTile0;

                // Sprite fetches are ignored just after a window tile push.
                // TODO: w.just_activated or w.active? Test needed!
                if self.w.just_activated {
                    self.w.just_activated = false;
                    return;
                }
            }

            // If there is a pending obj hit, discard the fetched bg pixels
            // and restart the obj prefetcher with the obj hit.
            // Note: the first obj prefetcher tick overlaps this tick.
            if self.is_obj_ready_to_be_fetched() {
                if !can_push_to_bg_fifo {
                    // The bg/win tile fetched is not thrown away: instead, it is
                    // cached so that the fetcher can start with it after the sprite
                    // has been merged into obj fifo.
                    self.cache_bg_win_fetch();
                }

                // Now fetching sprite.
                // Implicitly prevent pixel slice fetcher to push to bg fifo.
                self.is_fetching_sprite = true;

                /*self.of.entry = self.oam_entries[self.lx as usize].pull_back();*/
                self.of.entry = self.oam_entries[self.lx as usize].pop().unwrap(); // (me) TODO: Is this the same?
                self.obj_prefetcher_get_tile_0();
            }
        }
    }

    fn handle_pending_bg_fifo_fill(&mut self) {
        if self.pending_bg_fifo_fill {
            // Re-fill the entire bg fifo with pixel slice fetcher's data.
            assert!(self.bg_fifo.is_empty());
            self.pending_bg_fifo_fill = false;
            // (me) TODO!!!
            /*bg_fifo.set_size(8);*/
            self.fill_bg_fifo();
        }
    }

    fn handle_pending_window_activation(&mut self) {
        if self.w.activating {
            {
                // Standard case: actually activate window.
                self.activate_window();
            }

            self.w.activating = false;

            self.fetcher_tick_selector = FetcherTickSelector::BgWinPrefetcherGetTile0;
        }
    }

    fn activate_window(&mut self) {
        // Throw away the pixels in the BG fifo.
        self.bg_fifo.clear();

        // Activate window.
        self.w.active = true;
        self.w.just_activated = true;

        /*
        #if defined(ENABLE_DEBUGGER) || defined(ENABLE_ASSERTS)
            w.line_triggers.push_back(last_wx);
        #endif
        */

        // Reset the window tile counter.
        self.wf.tilemap_x = 0;
    }

    fn check_window_activation(&mut self) {
        // The conditions for which the window can be triggered are:
        // - at some point in the frame LY was equal to WY
        // - window is enabled in LCDC
        // - pixel transfer LX matches WX
        // Furthermore, on DMG there's a glitch that causes window to be
        // triggered even late by 1 dot (i.e. a BG/OBJ pixel is pushed instead and
        // all the window pixels are shifted right by 1 pixel).
        // This happens if LCDC.WIN_ENABLE was off and is turned on while LX == WX + 1.
        // [mealybug/m3_lcdc_win_en_change_multiple_wx]
        // Verified: this glitch does not happen on CGB.
        if self.w.active_for_frame
            && !self.w.active
            && self.registers.lcdc.window_enabled()
            && (self.lx == self.last_wx
                || (self.lx == self.last_wx + 1 && !self.last_lcdc.window_enabled()/* DMG glitch: window late by 1 dot case */))
        {
            self.setup_fetcher_for_window();
        }
    }

    fn setup_fetcher_for_window(&mut self) {
        assert!(!self.w.active);

        self.w.activating = true;

        // Increase the window line counter.
        self.w.wly = self.w.wly.wrapping_add(1);

        // Do not allow pixel slice fetcher to push to bg fifo.
        self.disable_pixel_slice_fetcher_push();

        // The next fetcher tick is skipped.
        self.fetcher_tick_selector = FetcherTickSelector::PixelSliceFetcherIdle;
    }

    fn reset_oam_scan_entries(&mut self) {
        /*ASSERT_CODE({
                for (uint32_t i = 0; i < array_size(oam_entries); i++) {
                    ASSERT(oam_entries[i].is_empty());
                }
            });

        #ifdef ENABLE_ASSERTS
            oam_entries_count = 0;
            oam_entries_not_served_count = 0;
        #endif

        #ifdef ENABLE_DEBUGGER
            scanline_oam_entries.clear();
            timings.hblank = 456 - (timings.oam_scan + timings.pixel_transfer);
        #endif*/

        self.oam_scan.count = 0;
        self.oam_scan.index = 0;
    }

    fn oam_scan_read_request(&mut self) {
        assert!(self.oam_scan.index < 40);
        self.oam.read_word_request(
            OAM_START + u16::from(OAM_ENTRY_BYTES) * u16::from(self.oam_scan.index),
        );
    }

    fn oam_scan_flush_read_request(&mut self) {
        // Note that PPU cannot access OAM while DMA transfer is in progress; in that case
        // it does not read at all and the oam registers will hold their old values.
        if !self.oam.is_acquired_by_dma() {
            self.reg_oam = self.oam.flush_read_word_request();
        }

        // Handle the new OAM entry
        self.handle_oam_scan_entry();
    }

    fn handle_oam_scan_entry(&mut self) {
        // Do nothing if 10 OAM entries have already been found
        if self.oam_scan.count < 10 {
            // Read OAM entry height
            let obj_height: u8 = TILE_WIDTH << u8::from(self.registers.lcdc.obj_size());

            // Check if the sprite is upon this scanline
            let oam_entry_y: u8 = self.reg_oam.a;
            let obj_y: i32 = i32::from(oam_entry_y) - i32::from(TILE_DOUBLE_HEIGHT);

            if obj_y <= i32::from(self.registers.ly)
                && i32::from(self.registers.ly) < obj_y + i32::from(obj_height)
            {
                let oam_entry_x: u8 = self.reg_oam.b;

                // Push OAM entry
                if oam_entry_x < 168 {
                    self.oam_entries[oam_entry_x as usize].push(OamScanEntry {
                        number: self.oam_scan.index,
                        y: oam_entry_y,
                        /*#if defined(ENABLE_DEBUGGER) || defined(ENABLE_ASSERTS)
                            oam_entry_x
                        #endif*/
                    });

                    /*#ifdef ENABLE_DEBUGGER
                        scanline_oam_entries.emplace_back(oam_scan.index, oam_entry_y, oam_entry_x);
                    #endif*/

                    /*#ifdef ENABLE_ASSERTS
                        ++oam_entries_count;
                    #endif*/
                }

                self.oam_scan.count += 1;
            }
        }

        self.oam_scan.index += 1;
    }

    // -------- Fetcher states ---------

    // ----------- bg / win ------------

    fn bg_prefetcher_get_tile_0(&mut self) {
        assert!(!self.is_fetching_sprite);

        // The prefetcher computes at this phase only the tile base address.
        // based on the tilemap X and Y coordinate and the tile map to use.
        // [mealybug/m3_lcdc_bg_map_change].
        self.setup_bg_pixel_slice_fetcher_tilemap_tile_address();

        {
            // Read the tile number (and the attributes, in CGB mode) from VRAM.
            self.read_bgwin_tile_number_and_attributes();
        }

        self.fetcher_tick_selector = FetcherTickSelector::BgPrefetcherGetTile1;
    }

    fn bg_prefetcher_get_tile_1(&mut self) {
        assert!(!self.is_fetching_sprite);
        self.fetcher_tick_selector = FetcherTickSelector::BgPixelSliceFetcherGetTileDataLow0;
    }

    fn bg_pixel_slice_fetcher_get_tile_data_low_0(&mut self) {
        assert!(!self.is_fetching_sprite);

        // Note that fetcher determinate the tile data address to read both in
        // GetTileDataLow and GetTileDataHigh just before access it from VRAM.
        // Therefore, changes to SCY or BG_WIN_TILE_DATA during these phases may
        // have bitplane desync effects
        // (e.g. read the low byte from a tile and the high byte from a different one).
        // [mealybug/m3_scy_change, mealybug/m3_lcdc_tile_sel_change]
        self.setup_bg_pixel_slice_fetcher_tile_data_address();

        // Read tile data from VRAM.
        {
            self.read_bgwin_tile_data_low();
        }

        self.fetcher_tick_selector = FetcherTickSelector::BgPixelSliceFetcherGetTileDataLow1;
    }

    fn bg_pixel_slice_fetcher_get_tile_data_low_1(&mut self) {
        assert!(!self.is_fetching_sprite);

        self.fetcher_tick_selector = FetcherTickSelector::BgPixelSliceFetcherGetTileDataHigh0;
    }

    fn bg_pixel_slice_fetcher_get_tile_data_high_0(&mut self) {
        assert!(!self.is_fetching_sprite);

        // Note that fetcher determinate the tile data address to read both in
        // GetTileDataLow and GetTileDataHigh just before access it from VRAM.
        // Therefore, changes to SCY or BG_WIN_TILE_DATA during these phases may
        // have bitplane desync effects
        // (e.g. read the low byte from a tile and the high byte from a different one).
        // [mealybug/m3_scy_change, mealybug/m3_lcdc_tile_sel_change]
        self.setup_bg_pixel_slice_fetcher_tile_data_address();

        {
            // Read tile data from VRAM.
            self.read_bgwin_tile_data_high();
        }

        self.fetcher_tick_selector = FetcherTickSelector::BgPixelSliceFetcherGetTileDataHigh1;
    }

    fn win_prefetcher_get_tile_0(&mut self) {
        assert!(!self.is_fetching_sprite);
        assert!(self.w.active_for_frame);
        assert!(self.w.active);

        // If the window is turned off, the fetcher switches back to the BG fetcher.
        if !self.registers.lcdc.window_enabled() {
            self.bg_prefetcher_get_tile_0();
            return;
        }

        // The prefetcher computes at this phase only the tile base address.
        // based on the tilemap X and Y coordinate and the tile map to use.
        // [mealybug/m3_lcdc_win_map_change].
        self.setup_win_pixel_slice_fetcher_tilemap_tile_address();

        // On CGB there's a glitch that is triggered if the condition LX == WX
        // is ever met (i.e. WX has been changed since window activation).
        // If this happens at GetTile0 phase, the tile number is not read,
        // instead the tile of the last fetch is used instead.
        // This also happens when WX == LX == 0. Indeed, the first window tile
        // fetch for WX ==  and SCX > 0 does not read the proper tile data,
        // instead it reads the tile data from tile number 0.
        // [mealybug/m3_wx_4_change (DMG mode)]
        {
            // Read the tile number (and the attributes, in CGB mode) from VRAM.
            self.read_bgwin_tile_number_and_attributes();
        }

        self.fetcher_tick_selector = FetcherTickSelector::WinPrefetcherGetTile1;
    }

    fn win_prefetcher_get_tile_1(&mut self) {
        assert!(!self.is_fetching_sprite);
        assert!(self.w.active_for_frame);
        assert!(self.w.active);

        // If the window is turned off, the fetcher switches back to the BG fetcher.
        if !self.registers.lcdc.window_enabled() {
            self.bg_prefetcher_get_tile_1();
            return;
        }

        self.fetcher_tick_selector = FetcherTickSelector::WinPixelSliceFetcherGetTileDataLow0;
    }

    fn bgwin_pixel_slice_fetcher_get_tile_data_high_1(&mut self) {
        assert!(!self.is_fetching_sprite);

        // The bg/win fetcher tile is increased only at this step.
        // Therefore, if the window aborts a bg fetch before this step,
        // the bg tile does not increment: it increments only if the
        // fetcher reaches the push stage (or a sprite aborts it).
        // The first window fetch does not increase the bg tile.
        if !self.w.just_activated {
            self.bwf.lx += TILE_WIDTH;
        }

        // Allow pixel slice fetcher to push to bg fifo.
        self.fetcher_tick_selector = FetcherTickSelector::PixelSliceFetcherIdle;
        self.enable_pixel_slice_fetcher_push();
    }

    // ------------- obj ---------------

    fn obj_prefetcher_get_tile_0(&mut self) {
        assert!(self.is_fetching_sprite);

        // Read two bytes from OAM (Tile Number and Attributes).
        // Note that if DMA transfer is in progress conflicts can occur and
        // we might end up reading from the OAM address the DMA is writing to
        // (but only if DMA writing request is pending, i.e. it is in T0 or T1).
        // [hacktix/strikethrough]

        // TODO: figure out exact timing of read request and read flush for obj prefetcher.
        self.oam.read_word_request(
            OAM_START
                + u16::from(OAM_ENTRY_BYTES) * u16::from(self.of.entry.number)
                + u16::from(BYTES_OAM_TILE_NUMBER),
        );

        self.fetcher_tick_selector = FetcherTickSelector::ObjPrefetcherGetTile1;
    }

    // ------- Fetcher states helpers ---------

    fn setup_obj_pixel_slice_fetcher_tile_data_address(&mut self) {
        let is_double_height = self.registers.lcdc.obj_size();
        let height_mask: u8 = if is_double_height { 0xF } else { 0x7 };

        let obj_y: u8 = self.of.entry.y - TILE_DOUBLE_HEIGHT;

        // The OBJ tile Y is always mapped within the range [0:height_mask].
        let mut tile_y: u8 = (self.registers.ly - obj_y) & height_mask;

        // (me) TODO: use a struct for attributes so I can get the Y_FLIP easier.
        if (self.of.attributes & 0b0100_0000) > 0 {
            // Take the opposite row within object height.
            tile_y ^= height_mask;
        }

        // Last bit is ignored for 8x16 OBJs.
        let tile_number: u8 = if is_double_height {
            self.of.tile_number & 0b1111_1110
        } else {
            self.of.tile_number
        };

        let vram_tile_addr: u16 = u16::from(TILE_BYTES) * u16::from(tile_number);

        self.psf.tile_data_vram_address =
            vram_tile_addr + u16::from(TILE_ROW_BYTES) * u16::from(tile_y);
    }

    fn setup_bg_pixel_slice_fetcher_tilemap_tile_address(&mut self) {
        let tilemap_x: u8 =
            ((self.bwf.lx.wrapping_add(self.registers.scx)) / TILE_WIDTH) % TILEMAP_WIDTH;
        let tilemap_y: u8 =
            ((self.registers.ly + self.registers.scy) / TILE_HEIGHT) % TILEMAP_HEIGHT;

        let tilemap_vram_addr_base: u16 = if self.registers.lcdc.bg_tile_map() {
            0x1C00
        } else {
            0x1800
        }; // 0x9800 or 0x9C00 (global)
        let tilemap_vram_addr_slack: u16 =
            (u16::from(TILEMAP_WIDTH) * u16::from(TILEMAP_CELL_BYTES) * u16::from(tilemap_y))
                + u16::from(tilemap_x);
        self.bwf.tilemap_tile_vram_addr = tilemap_vram_addr_base + tilemap_vram_addr_slack;

        /*#ifdef ENABLE_DEBUGGER
            bwf.tilemap_x = tilemap_x;
            bwf.tilemap_y = tilemap_y;
            bwf.tilemap_vram_addr = tilemap_vram_addr_base;
        #endif*/
    }

    #[allow(clippy::identity_op)]
    fn setup_bg_pixel_slice_fetcher_tile_data_address(&mut self) {
        let vram_tile_addr: u16 = if self.registers.lcdc.bg_and_window_tiles() {
            // unsigned addressing mode with 0x8000 as (global) base address
            0x0000 + u16::from(TILE_BYTES) * u16::from(self.bwf.tile_number)
        } else {
            // signed addressing mode with 0x9000 as (global) base address
            (0x1000 + i16::from(TILE_BYTES) * i16::from(self.bwf.tile_number.cast_signed()))
                .cast_unsigned()
        };

        let tile_y = (self.registers.ly + self.registers.scy) % TILE_HEIGHT;

        assert!(tile_y < 8);

        self.psf.tile_data_vram_address =
            vram_tile_addr + u16::from(TILE_ROW_BYTES) * u16::from(tile_y);
    }

    fn setup_win_pixel_slice_fetcher_tilemap_tile_address(&mut self) {
        // The window prefetcher has its own internal counter to determine the tile to fetch
        // (me) TODO: is this equivalent?
        /*const uint8_t tilemap_x = wf.tilemap_x++;*/
        let tilemap_x = self.wf.tilemap_x;
        self.wf.tilemap_x += 1;
        let tilemap_y = self.w.wly / TILE_HEIGHT;

        let tilemap_vram_addr_base: u16 = if self.registers.lcdc.window_tile_map() {
            0x1C00
        } else {
            0x1800
        }; // 0x9800 or 0x9C00 (global)
        let tilemap_vram_addr_slack: u16 =
            (u16::from(TILEMAP_WIDTH) * u16::from(TILEMAP_CELL_BYTES) * u16::from(tilemap_y))
                + u16::from(tilemap_x);
        self.bwf.tilemap_tile_vram_addr = tilemap_vram_addr_base + tilemap_vram_addr_slack;

        /*#ifdef ENABLE_DEBUGGER
            bwf.tilemap_x = tilemap_x;
            bwf.tilemap_y = tilemap_y;
            bwf.tilemap_vram_addr = tilemap_vram_addr_base;
        #endif*/
    }

    #[allow(clippy::identity_op)]
    fn setup_win_pixel_slice_fetcher_tile_data_address(&mut self) {
        let vram_tile_addr: u16 = if self.registers.lcdc.bg_and_window_tiles() {
            // unsigned addressing mode with 0x8000 as (global) base address
            0x0000 + u16::from(TILE_BYTES) * u16::from(self.bwf.tile_number)
        } else {
            // signed addressing mode with 0x9000 as (global) base address
            // (me) TODO: is this right?
            (0x1000_u16).wrapping_add_signed(
                i16::from(TILE_BYTES) * i16::from((self.bwf.tile_number).cast_signed()),
            )
        };

        let tile_y = self.w.wly % TILE_HEIGHT;

        assert!(tile_y < 8);

        self.psf.tile_data_vram_address =
            vram_tile_addr + u16::from(TILE_ROW_BYTES) * u16::from(tile_y);
    }

    fn read_bgwin_tile_number_and_attributes(&mut self) {
        // (me) TODO: is this equivalent?
        /*bwf.tile_number = vram.read<0>(bwf.tilemap_tile_vram_addr);*/
        self.bwf.tile_number = self.vram.vram[self.bwf.tilemap_tile_vram_addr as usize];
    }

    fn read_bgwin_tile_data_low(&mut self) {
        self.psf.tile_data_low = self.vram.vram[self.psf.tile_data_vram_address as usize];
    }

    fn read_bgwin_tile_data_high(&mut self) {
        self.psf.tile_data_high = self.vram.vram[self.psf.tile_data_vram_address as usize + 1];
    }

    fn read_obj_tile_data_low(&mut self) {
        self.psf.tile_data_low = self.vram.vram[self.psf.tile_data_vram_address as usize];
    }

    fn read_obj_tile_data_high(&mut self) {
        self.psf.tile_data_high = self.vram.vram[self.psf.tile_data_vram_address as usize + 1];
    }

    fn enable_pixel_slice_fetcher_push(&mut self) {
        self.pixel_slice_fetcher_push_enabled = true;
    }

    fn disable_pixel_slice_fetcher_push(&mut self) {
        self.pixel_slice_fetcher_push_enabled = false;
    }

    fn cache_bg_win_fetch(&mut self) {
        self.bwf.interrupted_fetch.tile_data_low = self.psf.tile_data_low;
        self.bwf.interrupted_fetch.tile_data_high = self.psf.tile_data_high;
        assert!(!self.bwf.interrupted_fetch.has_data);
        self.bwf.interrupted_fetch.has_data = true;
    }

    fn restore_bg_win_fetch(&mut self) {
        self.psf.tile_data_low = self.bwf.interrupted_fetch.tile_data_low;
        self.psf.tile_data_high = self.bwf.interrupted_fetch.tile_data_high;
        assert!(self.bwf.interrupted_fetch.has_data);
        self.bwf.interrupted_fetch.has_data = false;
    }

    fn write_lcdc(&mut self, value: u8) {
        let new_lcdc = LcdControl::from_bits(value);

        let en = new_lcdc.enabled();
        if en != self.registers.lcdc.enabled() {
            // Enabling or disabling the PPU happen instantly both on DMG and CGB.
            if en {
                self.turn_on();
            } else {
                self.turn_off();
            }
        }

        // (me) TODO: DocBoy only sets the lower 7 bits here...
        self.registers.lcdc = new_lcdc;
    }

    fn write_stat(&mut self, value: u8) {
        // STAT write takes effect 1 T-Cycle later on DMG, and during this T-Cycle it behaves as if FF
        // would have been written, i.e. all the STAT interrupts are enabled.
        // Verified: it happens only in DMG, not in CGB DMG mode.
        self.pending_write_stat.countdown = 1;
        self.pending_write_stat.value = value;

        self.registers.stat.set_lyc_int_select(true);
        self.registers.stat.set_mode2_int_select(true);
        self.registers.stat.set_mode1_int_select(true);
        self.registers.stat.set_mode0_int_select(true);
    }

    pub(super) fn read_byte(&self, index: u16) -> u8 {
        // (me) TODO: Implement DocBoy's non-trivial STAT and LCDC reads.
        match index {
            LCDC => self.registers.lcdc.into_bits(),
            STAT => self.registers.stat.into_bits() | 0b1000_0000, // First bit pulled high.
            SCY => self.registers.scy,
            SCX => self.registers.scx,
            LY => self.registers.ly,
            LYC => self.registers.lyc,
            BGP => self.registers.bgp.into(),
            OBP0 => self.registers.obp0.into(),
            OBP1 => self.registers.obp1.into(),
            WY => self.registers.wy,
            WX => self.registers.wx,
            // (me) TODO: Ignore reads from VRAM when access is blocked.
            VRAM_START..VRAM_END => self.vram.vram[(index - VRAM_START) as usize],
            _ => unreachable!(),
        }
    }

    pub(super) fn write_byte(&mut self, index: u16, value: u8) {
        match index {
            // (me) TODO: Ignore writes to VRAM when access is blocked.
            VRAM_START..VRAM_END => self.vram.vram[(index - VRAM_START) as usize] = value,
            // (me) TODO: Ignore writes to OAM when access is blocked.
            OAM_START..OAM_END => self.oam.oam[(index - OAM_START) as usize] = value,
            LCDC => self.write_lcdc(value),
            STAT => self.write_stat(value),
            SCY => self.registers.scy = value,
            SCX => self.registers.scx = value,
            LYC => self.registers.lyc = value,
            BGP => self.registers.bgp = value.into(),
            OBP0 => self.registers.obp0 = value.into(),
            OBP1 => self.registers.obp1 = value.into(),
            WY => self.registers.wy = value,
            WX => self.registers.wx = value,
            _ => unreachable!(),
        }
    }

    // Side-effect free reads.
    #[must_use]
    pub fn debug_read_byte(&self, index: u16) -> u8 {
        match index {
            LCDC => self.registers.lcdc.into_bits(),
            STAT => self.registers.stat.into_bits(),
            LY => self.registers.ly,
            _ => unreachable!(),
        }
    }
}

impl Default for Ppu {
    fn default() -> Self {
        Self {
            registers: IoRegisters::default(),
            tick_selector: TickSelector::OamScanAfterTurnOn,
            fetcher_tick_selector: FetcherTickSelector::BgPrefetcherGetTile0,

            last_stat_irq: false,
            enable_lyc_eq_ly_irq: true,
            pending_stat_irq: false,

            dots: 0,
            lx: 0,

            // TODO: ensure this is OAM_SCAN
            mode: IoRegisters::default().stat.mode(),

            last_ly: IoRegisters::default().ly,
            last_lyc: IoRegisters::default().lyc,
            last_bgp: IoRegisters::default().bgp,
            last_wx: IoRegisters::default().wx,
            last_lcdc: IoRegisters::default().lcdc,

            pending_write_stat: PendingWrite {
                countdown: 0,
                value: 0,
            },

            bg_fifo: VecDeque::with_capacity(8),
            obj_fifo: VecDeque::with_capacity(8),

            oam_entries: array::from_fn(|_| Vec::with_capacity(10)),

            pixel_slice_fetcher_push_enabled: false,
            pending_bg_fifo_fill: false,

            is_fetching_sprite: false,

            is_glitched_line_0: false,
            glitched_line_0_hblank_delay: 0,

            vblank_last_line_stat_mode_hblank_glitch: false,

            reg_oam: OamBusWord { a: 0, b: 0 },

            oam_scan: OamScan { count: 0, index: 0 },

            pixel_transfer: PixelTransfer {
                initial_scx: InitialScx {
                    to_discard: 0,
                    discarded: 0,
                },
            },

            w: Window {
                active_for_frame: false,
                wly: u8::MAX,

                activating: false,
                active: false,
                just_activated: false,
            },

            bwf: Bwf {
                lx: 0,
                tilemap_tile_vram_addr: 0,
                tile_number: 0,
                interrupted_fetch: InterruptedFetch {
                    has_data: false,
                    tile_data_low: 0,
                    tile_data_high: 0,
                },
            },

            wf: Wf { tilemap_x: 0 },

            of: ObjPrefetcher {
                entry: OamScanEntry { number: 0, y: 0 },
                tile_number: 0,
                attributes: 0,
            },

            psf: PixelSliceFetcher {
                tile_data_vram_address: 0,
                tile_data_low: 0,
                tile_data_high: 0,
            },

            vram: VramBus {
                vram: vec![0; VRAM_SIZE as usize]
                    .into_boxed_slice()
                    .try_into()
                    .unwrap(),
                acquired_by_ppu: false,
            },
            oam: OamBus {
                oam: vec![0; OAM_SIZE as usize]
                    .into_boxed_slice()
                    .try_into()
                    .unwrap(),

                address: 0,

                acquired_by_ppu: false,
                acquired_by_dma: false,
            },
            dma_controller: Dma::default(),
            lcd: Lcd::default(),
            interrupts: 0,
            cycles: 0,
        }
    }
}

impl PostBoot for Ppu {
    fn post_boot_mgb() -> Self {
        Self {
            // TODO: Actually fill in these values
            ..Default::default()
        }
    }
}
