//! Board support for the ESP32-4848S040C_I (ST7701S 480x480 RGB panel, GT911 touch, UART1).
//!
//! The C side lives in `panel.c`, built as an ESP-IDF extra component by esp-idf-sys.
//! Pins: panel RGB B4,5,6,7,15 G8,20,3,46,9,10 R11,12,13,14,0, DE18 VS17 HS16 CLK21,
//! 3-wire init CS39 SDA47 SCL48, BL38; GT911 SDA19 SCL45 (no reset/INT); UART1 pins are set in `panel.c`.
//! GPIO1/GPIO2 are the relay/audio pads: leave the relay board unfitted or remove R25-R27.
//! The PN532 (HSU) TX goes to GPIO2 (ESP RX), PN532 RX to GPIO1 (ESP TX).

use slint::platform::software_renderer::Rgb565Pixel;

pub const WIDTH: usize = 480;
pub const HEIGHT: usize = 480;

extern "C" {
    fn panel_init() -> i32;
    fn panel_draw(pixels: *const u16) -> i32;
    fn panel_touch(x: *mut i32, y: *mut i32) -> i32;
    fn panel_uart_write(data: *const u8, len: usize) -> i32;
    fn panel_uart_read(buf: *mut u8, len: usize, timeout_ms: u32) -> i32;
}

fn esp(code: i32, what: &str) -> Result<(), String> {
    if code == 0 {
        Ok(())
    } else {
        Err(format!("{what}: esp_err 0x{code:x}"))
    }
}

/// Initialises the panel, touch controller, backlight and UART1 (115200 8N1).
pub fn init() -> Result<(), String> {
    esp(unsafe { panel_init() }, "board init")
}

/// Copies a full 480x480 frame to the panel.
pub fn draw(pixels: &[Rgb565Pixel]) {
    assert_eq!(pixels.len(), WIDTH * HEIGHT, "frame must be 480x480");
    // Rgb565Pixel is a transparent u16 in native RGB565 order.
    let code = unsafe { panel_draw(pixels.as_ptr() as *const u16) };
    if code != 0 {
        log::warn!("panel draw failed: 0x{code:x}");
    }
}

/// Current touch point in panel pixels, or `None` when not touched or the bus failed.
pub fn touch() -> Option<(i32, i32)> {
    let (mut x, mut y) = (0, 0);
    (unsafe { panel_touch(&mut x, &mut y) } == 1).then_some((x, y))
}

pub fn uart_write(data: &[u8]) -> Result<(), String> {
    esp(
        unsafe { panel_uart_write(data.as_ptr(), data.len()) },
        "uart write",
    )
}

/// Reads up to `buf.len()` bytes, returning 0 on timeout.
pub fn uart_read(buf: &mut [u8], timeout_ms: u32) -> Result<usize, String> {
    let n = unsafe { panel_uart_read(buf.as_mut_ptr(), buf.len(), timeout_ms) };
    usize::try_from(n).map_err(|_| "uart read failed".to_string())
}
