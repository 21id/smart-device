# ESP-IDF component built by esp-idf-sys (extra_components, component_dirs = "src").
idf_component_register(
    SRCS "panel.c" "wifi.c"
    REQUIRES esp_lcd driver esp_rom esp_psram esp_wifi esp_netif esp_event
)
