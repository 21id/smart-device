// ESP32-4848S040C_I (Guition) board support: ST7701S 480x480 RGB565 panel, GT911 touch, UART1.
//
// Sources
//  - Pin map (vendor schematic): https://github.com/Figment-Sieve-Industries/esp32-4848s040-lab/blob/main/docs/02-pinout.md
//  - ST7701 init sequence ("type9", Guition ESP32-4848S040) and RGB timings (hsync 10/8/50,
//    vsync 10/8/20, 12 MHz, pclk active-high): https://github.com/moononournation/Arduino_GFX/blob/master/src/display/Arduino_RGB_Display.h
//  - esp_lcd RGB panel: https://docs.espressif.com/projects/esp-idf/en/v5.4/esp32s3/api-reference/peripherals/lcd/rgb_lcd.html
//  - GT911 register map (0x814E status, 0x8150 point 1), I2C 0x5D/0x14.
//
// The panel and the GT911 share an RC reset and have no ESP32 reset/INT line, so the touch
// controller is probed at both addresses and polled.
#include <stdint.h>
#include <string.h>

#include "driver/gpio.h"
#include "driver/i2c.h"
#include "driver/uart.h"
#include "esp_check.h"
#include "esp_heap_caps.h"
#include "esp_lcd_panel_ops.h"
#include "esp_lcd_panel_rgb.h"
#include "esp_log.h"
#include "esp_rom_sys.h"
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"

#define W 480
#define H 480

#define PIN_CS 39
#define PIN_SCK 48
#define PIN_SDA 47
#define PIN_BL 38
#define PIN_I2C_SDA 19
#define PIN_I2C_SCL 45
#define PIN_UART_TX 1
#define PIN_UART_RX 2

static const char *TAG = "panel";
static esp_lcd_panel_handle_t s_panel;
#define TOUCH_PORT I2C_NUM_0
#define TOUCH_TIMEOUT pdMS_TO_TICKS(50)
static uint8_t s_touch_addr;
static bool s_touch_down;
static bool s_first_touch_logged;
static int s_tx, s_ty;

// ---- ST7701 3-wire (9-bit, D/C first) bit-banged SPI ------------------------------------------
static inline void spi_bit(int b) {
    gpio_set_level(PIN_SDA, b);
    esp_rom_delay_us(1);
    gpio_set_level(PIN_SCK, 1);
    esp_rom_delay_us(1);
    gpio_set_level(PIN_SCK, 0);
}

static void spi_word(int dc, uint8_t v) {
    spi_bit(dc);
    for (int i = 7; i >= 0; i--) spi_bit((v >> i) & 1);
}

static void st7701_cmd(uint8_t cmd, const uint8_t *d, size_t n) {
    gpio_set_level(PIN_SCK, 0);
    gpio_set_level(PIN_CS, 0);
    esp_rom_delay_us(2);
    spi_word(0, cmd);
    for (size_t i = 0; i < n; i++) spi_word(1, d[i]);
    esp_rom_delay_us(2);
    gpio_set_level(PIN_CS, 1);
    esp_rom_delay_us(5);
}

#define BK(p) 0xFF, 5, 0x77, 0x01, 0x00, 0x00, (p)
// Table of {cmd, n, data[n]}. cmd 0x00 is a delay of n milliseconds (NOP in the controller).
static const uint8_t INIT[] = {
    0x01, 0,
    0x00, 120,
    BK(0x10),
    0xC0, 2, 0x3B, 0x00,
    0xC1, 2, 0x0D, 0x02,
    0xC2, 2, 0x31, 0x05,
    0xCD, 1, 0x00,
    0xB0, 16, 0x00, 0x11, 0x18, 0x0E, 0x11, 0x06, 0x07, 0x08, 0x07, 0x22, 0x04, 0x12, 0x0F, 0xAA, 0x31, 0x18,
    0xB1, 16, 0x00, 0x11, 0x19, 0x0E, 0x12, 0x07, 0x08, 0x08, 0x08, 0x22, 0x04, 0x11, 0x11, 0xA9, 0x32, 0x18,
    BK(0x11),
    0xB0, 1, 0x60,
    0xB1, 1, 0x32,
    // (identical to Arduino_GFX st7701_type9 / aquaElectronics Guition 4848S040 table)
    0xB2, 1, 0x07,
    0xB3, 1, 0x80,
    0xB5, 1, 0x49,
    0xB7, 1, 0x85,
    0xB8, 1, 0x21,
    0xC1, 1, 0x78,
    0xC2, 1, 0x78,
    0xE0, 3, 0x00, 0x1B, 0x02,
    0xE1, 11, 0x08, 0xA0, 0x00, 0x00, 0x07, 0xA0, 0x00, 0x00, 0x00, 0x44, 0x44,
    0xE2, 12, 0x11, 0x11, 0x44, 0x44, 0xED, 0xA0, 0x00, 0x00, 0xEC, 0xA0, 0x00, 0x00,
    0xE3, 4, 0x00, 0x00, 0x11, 0x11,
    0xE4, 2, 0x44, 0x44,
    0xE5, 16, 0x0A, 0xE9, 0xD8, 0xA0, 0x0C, 0xEB, 0xD8, 0xA0, 0x0E, 0xED, 0xD8, 0xA0, 0x10, 0xEF, 0xD8, 0xA0,
    0xE6, 4, 0x00, 0x00, 0x11, 0x11,
    0xE7, 2, 0x44, 0x44,
    0xE8, 16, 0x09, 0xE8, 0xD8, 0xA0, 0x0B, 0xEA, 0xD8, 0xA0, 0x0D, 0xEC, 0xD8, 0xA0, 0x0F, 0xEE, 0xD8, 0xA0,
    0xEB, 7, 0x02, 0x00, 0xE4, 0xE4, 0x88, 0x00, 0x40,
    0xEC, 2, 0x3C, 0x00,
    0xED, 16, 0xAB, 0x89, 0x76, 0x54, 0x02, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x20, 0x45, 0x67, 0x98, 0xBA,
    BK(0x13),
    0xE5, 1, 0xE4,
    BK(0x00),
    0x3A, 1, 0x60,
    0x00, 10,
    0x11, 0,
    0x00, 120,
    0x29, 0,
    0x00, 20,
};

static void st7701_init(void) {
    gpio_config_t io = {
        .pin_bit_mask = (1ULL << PIN_CS) | (1ULL << PIN_SCK) | (1ULL << PIN_SDA),
        .mode = GPIO_MODE_OUTPUT,
    };
    gpio_config(&io);
    gpio_set_level(PIN_CS, 1);
    gpio_set_level(PIN_SCK, 0);
    gpio_set_level(PIN_SDA, 0);
    vTaskDelay(pdMS_TO_TICKS(50)); // RC power-on reset (shared with GT911) must have released
    for (size_t i = 0; i < sizeof INIT;) {
        uint8_t cmd = INIT[i], n = INIT[i + 1];
        if (cmd == 0x00) vTaskDelay(pdMS_TO_TICKS(n));
        else st7701_cmd(cmd, &INIT[i + 2], n);
        i += 2 + (cmd == 0x00 ? 0 : n);
    }
}

// ---- RGB panel ---------------------------------------------------------------------------------
static esp_err_t panel_start(void) {
    esp_lcd_rgb_panel_config_t cfg = {
        .clk_src = LCD_CLK_SRC_DEFAULT,
        .timings = {
            .pclk_hz = 12 * 1000 * 1000,
            .h_res = W,
            .v_res = H,
            .hsync_pulse_width = 8,
            .hsync_back_porch = 50,
            .hsync_front_porch = 10,
            .vsync_pulse_width = 8,
            .vsync_back_porch = 20,
            .vsync_front_porch = 10,
            .flags = {.hsync_idle_low = 0, .vsync_idle_low = 0, .de_idle_high = 0,
                      .pclk_active_neg = 0, .pclk_idle_high = 0},
        },
        .data_width = 16,
        .bits_per_pixel = 16,
        .num_fbs = 1,
        .bounce_buffer_size_px = W * 10,
        .hsync_gpio_num = 16,
        .vsync_gpio_num = 17,
        .de_gpio_num = 18,
        .pclk_gpio_num = 21,
        .disp_gpio_num = -1,
        // data bit order for RGB565: B0..B4, G0..G5, R0..R4
        .data_gpio_nums = {4, 5, 6, 7, 15, 8, 20, 3, 46, 9, 10, 11, 12, 13, 14, 0},
        .flags = {.fb_in_psram = 1},
    };
    ESP_RETURN_ON_ERROR(esp_lcd_new_rgb_panel(&cfg, &s_panel), TAG, "rgb panel");
    ESP_RETURN_ON_ERROR(esp_lcd_panel_reset(s_panel), TAG, "reset");
    return esp_lcd_panel_init(s_panel);
}

// ---- GT911 -------------------------------------------------------------------------------------
static esp_err_t gt_read(uint16_t reg, uint8_t *buf, size_t n) {
    uint8_t a[2] = {reg >> 8, reg & 0xFF};
    return i2c_master_write_read_device(TOUCH_PORT, s_touch_addr, a, 2, buf, n, TOUCH_TIMEOUT);
}

static esp_err_t gt_probe(uint8_t addr) {
    i2c_cmd_handle_t c = i2c_cmd_link_create();
    if (!c) return ESP_ERR_NO_MEM;
    i2c_master_start(c);
    i2c_master_write_byte(c, (addr << 1) | I2C_MASTER_WRITE, true);
    i2c_master_stop(c);
    esp_err_t e = i2c_master_cmd_begin(TOUCH_PORT, c, TOUCH_TIMEOUT);
    i2c_cmd_link_delete(c);
    return e;
}

static esp_err_t touch_start(void) {
    i2c_config_t bc = {
        .mode = I2C_MODE_MASTER,
        .sda_io_num = PIN_I2C_SDA,
        .scl_io_num = PIN_I2C_SCL,
        .sda_pullup_en = GPIO_PULLUP_DISABLE, // 4.7k external pull-ups; GPIO45 is a strapping pin
        .scl_pullup_en = GPIO_PULLUP_DISABLE,
        .master.clk_speed = 400000,
    };
    ESP_RETURN_ON_ERROR(i2c_param_config(TOUCH_PORT, &bc), TAG, "i2c config");
    ESP_RETURN_ON_ERROR(i2c_driver_install(TOUCH_PORT, I2C_MODE_MASTER, 0, 0, 0), TAG, "i2c install");
    static const uint8_t addrs[] = {0x5D, 0x14};
    for (size_t i = 0; i < sizeof addrs; i++) {
        if (gt_probe(addrs[i]) != ESP_OK) continue;
        s_touch_addr = addrs[i];
        uint8_t id[4];
        ESP_RETURN_ON_ERROR(gt_read(0x8140, id, sizeof id), TAG, "GT911 product id");
        ESP_LOGI(TAG, "GT911 at 0x%02X, product id %c%c%c%c", addrs[i], id[0], id[1], id[2], id[3]);
        return ESP_OK;
    }
    ESP_LOGE(TAG, "GT911 not found at 0x5D or 0x14");
    return ESP_ERR_NOT_FOUND;
}

// ---- C API used by Rust (board.rs) -------------------------------------------------------------
int panel_init(void) {
    if (heap_caps_get_total_size(MALLOC_CAP_SPIRAM) == 0) {
        ESP_LOGE(TAG, "PSRAM not available");
        return ESP_ERR_NO_MEM;
    }
    // Same order as Arduino_GFX: configure the controller over 3-wire SPI first, then start RGB scan-out.
    st7701_init();
    esp_err_t e = panel_start();
    if (e != ESP_OK) return e;
    ESP_LOGI(TAG, "LCD ST7701 %dx%d RGB panel initialised", W, H);
    if ((e = touch_start()) != ESP_OK) return e;

    uart_config_t uc = {.baud_rate = 115200, .data_bits = UART_DATA_8_BITS, .parity = UART_PARITY_DISABLE,
                        .stop_bits = UART_STOP_BITS_1, .flow_ctrl = UART_HW_FLOWCTRL_DISABLE,
                        .source_clk = UART_SCLK_DEFAULT};
    if ((e = uart_driver_install(UART_NUM_1, 1024, 1024, 0, NULL, 0)) != ESP_OK) return e;
    if ((e = uart_param_config(UART_NUM_1, &uc)) != ESP_OK) return e;
    if ((e = uart_set_pin(UART_NUM_1, PIN_UART_TX, PIN_UART_RX, UART_PIN_NO_CHANGE, UART_PIN_NO_CHANGE)) != ESP_OK)
        return e;
    ESP_LOGI(TAG, "UART1 up: TX=%d RX=%d 115200 8N1", PIN_UART_TX, PIN_UART_RX);

    // Backlight (active high) only once the panel is running, full brightness.
    gpio_config_t bl = {.pin_bit_mask = 1ULL << PIN_BL, .mode = GPIO_MODE_OUTPUT};
    gpio_config(&bl);
    gpio_set_level(PIN_BL, 1);
    return ESP_OK;
}

// pixels: W*H RGB565 in panel (native little-endian) order.
int panel_draw(const uint16_t *pixels) {
    static bool first = true;
    if (first) {
        first = false;
        ESP_LOGI(TAG, "first frame px: (0,0)=%04X (239,239)=%04X (479,0)=%04X (0,479)=%04X (479,479)=%04X row0[0..3]=%04X %04X %04X %04X",
                 pixels[0], pixels[239 * W + 239], pixels[W - 1], pixels[479 * W], pixels[479 * W + 479],
                 pixels[0], pixels[1], pixels[2], pixels[3]);
    }
    return esp_lcd_panel_draw_bitmap(s_panel, 0, 0, W, H, pixels);
}

// Returns 1 and the coordinates while touched, 0 otherwise, <0 on bus error.
int panel_touch(int *x, int *y) {
    uint8_t st;
    esp_err_t e = gt_read(0x814E, &st, 1);
    if (e != ESP_OK) return -1;
    if (st & 0x80) {
        uint8_t zero = 0;
        if (st & 0x0F) {
            uint8_t p[8]; // 0x814F track id, 0x8150 X low, 0x8151 X high, 0x8152 Y low, 0x8153 Y high
            if ((e = gt_read(0x814F, p, 5)) != ESP_OK) return -1;
            s_tx = p[1] | (p[2] << 8);
            s_ty = p[3] | (p[4] << 8);
            s_touch_down = true;
            if (!s_first_touch_logged) {
                s_first_touch_logged = true;
                ESP_LOGI(TAG, "first touch: status=0x%02X id=%u raw x=%d y=%d", st, p[0], s_tx, s_ty);
            }
        } else {
            s_touch_down = false;
        }
        uint8_t clr[3] = {0x81, 0x4E, zero};
        if ((e = i2c_master_write_to_device(TOUCH_PORT, s_touch_addr, clr, 3, TOUCH_TIMEOUT)) != ESP_OK) return -1;
    }
    if (!s_touch_down) return 0;
    *x = s_tx < 0 ? 0 : (s_tx >= W ? W - 1 : s_tx);
    *y = s_ty < 0 ? 0 : (s_ty >= H ? H - 1 : s_ty);
    return 1;
}

int panel_uart_write(const uint8_t *data, size_t len) {
    int n = uart_write_bytes(UART_NUM_1, data, len);
    if (n < 0 || (size_t)n != len) return -1;
    return uart_wait_tx_done(UART_NUM_1, pdMS_TO_TICKS(1000)) == ESP_OK ? 0 : -1;
}

// Returns bytes read (0 on timeout) or <0 on error.
int panel_uart_read(uint8_t *buf, size_t len, uint32_t timeout_ms) {
    return uart_read_bytes(UART_NUM_1, buf, len, pdMS_TO_TICKS(timeout_ms));
}
