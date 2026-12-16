#include <stdbool.h>
#include <string.h>
#include "esp_event.h"
#include "esp_log.h"
#include "esp_netif.h"
#include "esp_wifi.h"
#include "esp_heap_caps.h"
#include "freertos/FreeRTOS.h"
#include "freertos/event_groups.h"
#include "freertos/timers.h"

static const char *TAG = "terminal_wifi";
static volatile bool s_up;
static bool s_started;
static TimerHandle_t s_timer;
static uint32_t s_backoff_ms = 1000;

static void retry_cb(TimerHandle_t t) {
    (void)t;
    esp_err_t e = esp_wifi_connect();
    if (e != ESP_OK) ESP_LOGW(TAG, "connect: %s", esp_err_to_name(e));
}

static void on_event(void *arg, esp_event_base_t base, int32_t id, void *data) {
    (void)arg;
    if (base == WIFI_EVENT && id == WIFI_EVENT_STA_START) {
        ESP_LOGI(TAG, "state: started");
        esp_wifi_connect();
    } else if (base == WIFI_EVENT && id == WIFI_EVENT_STA_DISCONNECTED) {
        wifi_event_sta_disconnected_t *d = data;
        s_up = false;
        ESP_LOGW(TAG, "state: disconnected reason=%d retry_ms=%u", d ? d->reason : -1, (unsigned)s_backoff_ms);
        if (s_timer) {
            xTimerChangePeriod(s_timer, pdMS_TO_TICKS(s_backoff_ms), 0);
            xTimerStart(s_timer, 0);
        }
        if (s_backoff_ms < 30000) s_backoff_ms *= 2;
    } else if (base == IP_EVENT && id == IP_EVENT_STA_GOT_IP) {
        s_up = true;
        s_backoff_ms = 1000;
        ESP_LOGI(TAG, "state: got ip");
    }
}

static int fail(const char *step, esp_err_t e) {
    ESP_LOGE(TAG, "%s failed: %s (internal free=%u largest=%u)", step, esp_err_to_name(e),
             (unsigned)heap_caps_get_free_size(MALLOC_CAP_INTERNAL),
             (unsigned)heap_caps_get_largest_free_block(MALLOC_CAP_INTERNAL));
    return e;
}

int terminal_wifi_start(const char *ssid, const char *password) {
    if (!ssid || !*ssid) return ESP_ERR_INVALID_ARG;
    esp_err_t e;
    if (!s_started) {
        if ((e = esp_netif_init()) != ESP_OK) return fail("netif_init", e);
        e = esp_event_loop_create_default();
        if (e != ESP_OK && e != ESP_ERR_INVALID_STATE) return fail("event_loop", e);
        if (!esp_netif_create_default_wifi_sta()) return fail("create_sta", ESP_ERR_NO_MEM);
        wifi_init_config_t cfg = WIFI_INIT_CONFIG_DEFAULT();
        if ((e = esp_wifi_init(&cfg)) != ESP_OK) return fail("wifi_init", e);
        s_timer = xTimerCreate("wifi_retry", pdMS_TO_TICKS(1000), pdFALSE, NULL, retry_cb);
        if ((e = esp_event_handler_register(WIFI_EVENT, ESP_EVENT_ANY_ID, on_event, NULL)) != ESP_OK) return fail("reg_wifi", e);
        if ((e = esp_event_handler_register(IP_EVENT, IP_EVENT_STA_GOT_IP, on_event, NULL)) != ESP_OK) return fail("reg_ip", e);
        if ((e = esp_wifi_set_mode(WIFI_MODE_STA)) != ESP_OK) return fail("set_mode", e);
        s_started = true;
    }
    wifi_config_t wc;
    memset(&wc, 0, sizeof wc);
    strlcpy((char *)wc.sta.ssid, ssid, sizeof wc.sta.ssid);
    if (password) strlcpy((char *)wc.sta.password, password, sizeof wc.sta.password);
    wc.sta.threshold.authmode = (password && *password) ? WIFI_AUTH_WPA_PSK : WIFI_AUTH_OPEN;
    wc.sta.pmf_cfg.capable = true;
    if ((e = esp_wifi_set_config(WIFI_IF_STA, &wc)) != ESP_OK) return fail("set_config", e);
    if ((e = esp_wifi_start()) != ESP_OK) return fail("wifi_start", e);
    ESP_LOGI(TAG, "state: start requested");
    return ESP_OK;
}

bool terminal_wifi_up(void) { return s_up; }
