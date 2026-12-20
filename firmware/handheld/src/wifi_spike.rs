//! THROWAWAY SPIKE: measure heap headroom with Wi-Fi and TLS running next to the UI.
//!
//! Compiled only with the `wifi-spike` feature. See docs/spike-wifi-heap.md.
//!
//! Everything here runs on one dedicated thread. Every failure is logged and the
//! loop carries on; nothing in this file may panic or touch the UI thread.

use std::time::{Duration, Instant};

use anyhow::{anyhow, Context};
use esp_idf_svc::eventloop::EspSystemEventLoop;
use esp_idf_svc::hal::modem::Modem;
use esp_idf_svc::http::client::{Configuration as HttpConfiguration, EspHttpConnection};
use esp_idf_svc::http::Method;
use esp_idf_svc::sys;
use esp_idf_svc::wifi::{AuthMethod, BlockingWifi, ClientConfiguration, Configuration, EspWifi};

/// Looked up through `util::get_system_file_path`, so normally
/// `/sdcard/system/wifi-spike.json`.
const CONFIG_FILE: &str = "wifi-spike.json";

/// Delay between `start` (called once the UI exists) and the first cycle.
const START_DELAY: Duration = Duration::from_secs(15);
/// Pause between the end of one cycle and the start of the next.
const CYCLE_INTERVAL: Duration = Duration::from_secs(30);
/// Timeout for each HTTP request.
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
/// Size of the buffer the response body is read into (and discarded from).
const BODY_BUFFER_SIZE: usize = 4096;
/// Stack of the spike thread. The TLS handshake runs on this stack. It is
/// allocated from the heap once, so it is a constant cost in every snapshot;
/// `stack_hwm` in each snapshot says how much of it was never used.
const THREAD_STACK_SIZE: usize = 16 * 1024;

/// `esp_chip_info_t` from esp_chip_info.h, which is not in the esp-idf-sys bindings.
#[repr(C)]
#[derive(Default)]
struct ChipInfo {
    model: u32,
    features: u32,
    revision: u16,
    cores: u8,
}

const CHIP_ESP32S3: u32 = 9;

extern "C" {
    fn esp_chip_info(out_info: *mut ChipInfo);
}

struct Config {
    ssid: String,
    password: String,
    urls: Vec<String>,
}

/// Log what the chip is and how much memory it has. Called once at boot and
/// again at the start of every cycle, because the USB console only buffers
/// about 1 KB while no host is attached.
pub fn log_system_info() {
    let mut chip = ChipInfo::default();
    unsafe { esp_chip_info(&mut chip) };
    let model = if chip.model == CHIP_ESP32S3 {
        "ESP32-S3"
    } else {
        "unknown"
    };

    let mut flash_bytes: u32 = 0;
    let flash_err = unsafe { sys::esp_flash_get_size(core::ptr::null_mut(), &mut flash_bytes) };

    // Package eFuses (EFUSE_BLK1) say what is inside the chip package,
    // independent of whether PSRAM support is compiled in:
    //   PKG_VERSION  bit 117, 3 bits
    //   FLASH_CAP    bit 123, 3 bits  {0: none, 1: 8M, 2: 4M}
    //   PSRAM_CAP    bit 131, 2 bits  {0: none, 1: 8M, 2: 2M}
    //   PSRAM_VENDOR bit 135, 2 bits  {0: none, 1: AP 3.3 V, 2: AP 1.8 V}
    let (word3, word4) = unsafe {
        (
            sys::esp_efuse_read_reg(sys::esp_efuse_block_t_EFUSE_BLK1, 3),
            sys::esp_efuse_read_reg(sys::esp_efuse_block_t_EFUSE_BLK1, 4),
        )
    };
    let pkg_version = (word3 >> 21) & 0x7;
    let flash_cap = (word3 >> 27) & 0x7;
    let psram_cap = (word4 >> 3) & 0x3;
    let psram_vendor = (word4 >> 7) & 0x3;

    let psram_heap = unsafe { sys::heap_caps_get_total_size(sys::MALLOC_CAP_SPIRAM) };
    let internal_total = unsafe { sys::heap_caps_get_total_size(sys::MALLOC_CAP_INTERNAL) };
    let free = unsafe { sys::esp_get_free_heap_size() };
    let largest = unsafe { sys::heap_caps_get_largest_free_block(sys::MALLOC_CAP_INTERNAL) };

    log::info!(
        "SPIKE sys chip={} rev=v{}.{} cores={} flash_bytes={} flash_err={} \
         efuse_pkg={} efuse_flash_cap={} efuse_psram_cap={} efuse_psram_vendor={} \
         psram_detected={} psram_heap={} spiram_compiled={} \
         internal_total={} free={} largest_int={}",
        model,
        chip.revision / 100,
        chip.revision % 100,
        chip.cores,
        flash_bytes,
        flash_err,
        pkg_version,
        flash_cap,
        psram_cap,
        psram_vendor,
        psram_cap != 0 || psram_heap != 0,
        psram_heap,
        spiram_compiled(),
        internal_total,
        free,
        largest,
    );
    log::info!(
        "SPIKE tls in_len={} out_len={} dynamic_buffer={}",
        sys::CONFIG_MBEDTLS_SSL_IN_CONTENT_LEN,
        sys::CONFIG_MBEDTLS_SSL_OUT_CONTENT_LEN,
        tls_dynamic_buffer(),
    );
}

#[allow(unexpected_cfgs)]
fn spiram_compiled() -> bool {
    cfg!(esp_idf_spiram)
}

#[allow(unexpected_cfgs)]
fn tls_dynamic_buffer() -> bool {
    cfg!(esp_idf_mbedtls_dynamic_buffer)
}

/// Start the spike thread. Call once, after the UI has been created.
pub fn start(modem: Option<Modem>) {
    let Some(modem) = modem else {
        log::error!("SPIKE no modem peripheral, not starting");
        return;
    };
    let result = std::thread::Builder::new()
        .name("wifi_spike".to_string())
        .stack_size(THREAD_STACK_SIZE)
        .spawn(move || run(modem));
    if let Err(e) = result {
        log::error!("SPIKE failed to spawn thread: {e}");
    }
}

fn run(mut modem: Modem) {
    std::thread::sleep(START_DELAY);

    let config = match load_config() {
        Ok(Some(config)) => config,
        Ok(None) => {
            log::warn!("SPIKE {CONFIG_FILE} not found in /sdcard/system, spike disabled");
            return;
        }
        Err(e) => {
            log::error!("SPIKE bad {CONFIG_FILE}, spike disabled: {e:#}");
            return;
        }
    };
    log::info!(
        "SPIKE config ssid={:?} password_set={} urls={}",
        config.ssid,
        !config.password.is_empty(),
        config.urls.len()
    );

    let mut snapshots = Snapshots::default();
    let mut body = vec![0u8; BODY_BUFFER_SIZE];
    // The system event loop (and, after the first cycle, the lwIP task) are
    // never torn down by ESP-IDF, so "idle" from cycle 2 on includes them.
    // Cycle 1 "idle" is the only snapshot taken before any of that exists.
    let mut sysloop: Option<EspSystemEventLoop> = None;

    loop {
        snapshots.cycle += 1;
        log_system_info();
        snapshots.take("idle", "");

        if sysloop.is_none() {
            match EspSystemEventLoop::take() {
                Ok(l) => sysloop = Some(l),
                Err(e) => log::error!("SPIKE event loop: {e}"),
            }
        }
        if let Some(sysloop) = sysloop.as_ref() {
            cycle(&mut modem, sysloop, &config, &mut body, &mut snapshots);
        }

        std::thread::sleep(CYCLE_INTERVAL);
    }
}

fn load_config() -> anyhow::Result<Option<Config>> {
    let path = crate::util::get_system_file_path(CONFIG_FILE);
    if !path.is_file() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&path).context("read")?;
    // serde_json errors carry a line and column, never the file contents.
    let json: serde_json::Value = serde_json::from_str(&text).context("parse")?;
    let ssid = json
        .get("ssid")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("missing \"ssid\""))?
        .to_string();
    let password = json
        .get("password")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let urls = json
        .get("urls")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    Ok(Some(Config {
        ssid,
        password,
        urls,
    }))
}

/// One pass: Wi-Fi up, GET every URL, Wi-Fi down.
fn cycle(
    modem: &mut Modem,
    sysloop: &EspSystemEventLoop,
    config: &Config,
    body: &mut [u8],
    snapshots: &mut Snapshots,
) {
    let started = Instant::now();
    match wifi_up(modem, sysloop, config) {
        Ok(wifi) => {
            snapshots.take(
                "wifi-up",
                &format!("ms={} {}", started.elapsed().as_millis(), link_info(&wifi)),
            );
            for url in &config.urls {
                get_and_snapshot(url, body, snapshots);
            }
            // Dropping stops the driver, calls esp_wifi_deinit and destroys the netifs.
            drop(wifi);
        }
        Err(e) => {
            // The partially started driver was dropped (and so deinitialized) on the error path.
            snapshots.take(
                "wifi-fail",
                &format!("ms={} err=\"{e:#}\"", started.elapsed().as_millis()),
            );
        }
    }
    snapshots.take("wifi-down", "");
}

fn wifi_up<'d>(
    modem: &'d mut Modem,
    sysloop: &EspSystemEventLoop,
    config: &Config,
) -> anyhow::Result<BlockingWifi<EspWifi<'d>>> {
    // No NVS handle: do not let the Wi-Fi driver persist credentials.
    let wifi = EspWifi::new(modem, sysloop.clone(), None).context("wifi init")?;
    let mut wifi = BlockingWifi::wrap(wifi, sysloop.clone()).context("wifi wrap")?;

    let client = ClientConfiguration {
        ssid: config
            .ssid
            .as_str()
            .try_into()
            .map_err(|_| anyhow!("ssid too long"))?,
        password: config
            .password
            .as_str()
            .try_into()
            .map_err(|_| anyhow!("password too long"))?,
        auth_method: if config.password.is_empty() {
            AuthMethod::None
        } else {
            AuthMethod::WPA2Personal
        },
        ..Default::default()
    };
    wifi.set_configuration(&Configuration::Client(client))
        .context("wifi config")?;
    wifi.start().context("wifi start")?;
    wifi.connect().context("wifi connect")?;
    wifi.wait_netif_up().context("wifi dhcp")?;
    Ok(wifi)
}

fn link_info(wifi: &BlockingWifi<EspWifi<'_>>) -> String {
    let ip = wifi
        .wifi()
        .sta_netif()
        .get_ip_info()
        .map(|info| info.ip.to_string())
        .unwrap_or_else(|_| "?".to_string());
    let mut ap = sys::wifi_ap_record_t::default();
    let rssi = if unsafe { sys::esp_wifi_sta_get_ap_info(&mut ap) } == sys::ESP_OK {
        ap.rssi as i32
    } else {
        0
    };
    format!("ip={ip} rssi={rssi} channel={}", ap.primary)
}

/// GET one URL and take the "after <url>" snapshot while the connection (and
/// for https the TLS session) is still open. It is closed right afterwards, so
/// the next snapshot shows the heap with it gone.
fn get_and_snapshot(url: &str, body: &mut [u8], snapshots: &mut Snapshots) {
    let label = format!("after {url}");
    let started = Instant::now();

    let http_config = HttpConfiguration {
        timeout: Some(HTTP_TIMEOUT),
        crt_bundle_attach: Some(sys::esp_crt_bundle_attach),
        ..Default::default()
    };
    let mut connection = match EspHttpConnection::new(&http_config) {
        Ok(c) => c,
        Err(e) => {
            snapshots.take(&label, &format!("err=\"client init: {e}\""));
            return;
        }
    };

    let mut bytes = 0usize;
    let result = get(&mut connection, url, body, &mut bytes);
    let ms = started.elapsed().as_millis();
    let extra = match result {
        Ok(status) => format!("status={status} bytes={bytes} ms={ms}"),
        Err(e) => format!("status=0 bytes={bytes} ms={ms} err=\"{e:#}\""),
    };
    snapshots.take(&label, &extra);
}

fn get(
    connection: &mut EspHttpConnection,
    url: &str,
    body: &mut [u8],
    bytes: &mut usize,
) -> anyhow::Result<u16> {
    connection
        .initiate_request(Method::Get, url, &[])
        .context("request")?;
    connection.initiate_response().context("response")?;
    let status = connection.status();
    loop {
        let n = connection.read(body).context("read body")?;
        if n == 0 {
            return Ok(status);
        }
        *bytes += n;
    }
}

#[derive(Default)]
struct Snapshots {
    cycle: u32,
    /// Whether heap_caps_monitor_local_minimum_free_size is currently running.
    monitoring: bool,
}

impl Snapshots {
    /// Log one greppable line:
    ///
    /// `SPIKE cycle=N snap="label" free=.. min_ever=.. min_step=.. largest_int=.. free_int=.. stack_hwm=.. <extra>`
    ///
    /// * `free`: esp_get_free_heap_size
    /// * `min_ever`: esp_get_minimum_free_heap_size (low-water mark since boot)
    /// * `min_step`: low-water mark since the previous snapshot
    /// * `largest_int`: heap_caps_get_largest_free_block(MALLOC_CAP_INTERNAL)
    /// * `free_int`: heap_caps_get_free_size(MALLOC_CAP_INTERNAL)
    /// * `stack_hwm`: bytes of the spike thread's stack that were never used
    fn take(&mut self, label: &str, extra: &str) {
        unsafe {
            // While local monitoring runs, the "minimum free" getters report the
            // low-water mark since it was started. Stopping it folds that back
            // into the since-boot value, which is what min_ever must report.
            let min_step = if self.monitoring {
                sys::heap_caps_get_minimum_free_size(sys::MALLOC_CAP_DEFAULT) as i64
            } else {
                -1
            };
            if self.monitoring {
                sys::heap_caps_monitor_local_minimum_free_size_stop();
                self.monitoring = false;
            }
            let free = sys::esp_get_free_heap_size();
            let min_ever = sys::esp_get_minimum_free_heap_size();
            let largest_int = sys::heap_caps_get_largest_free_block(sys::MALLOC_CAP_INTERNAL);
            let free_int = sys::heap_caps_get_free_size(sys::MALLOC_CAP_INTERNAL);
            let stack_hwm = sys::uxTaskGetStackHighWaterMark(core::ptr::null_mut());

            log::info!(
                "SPIKE cycle={} snap=\"{}\" free={} min_ever={} min_step={} largest_int={} free_int={} stack_hwm={} {}",
                self.cycle,
                label,
                free,
                min_ever,
                min_step,
                largest_int,
                free_int,
                stack_hwm,
                extra,
            );

            if sys::heap_caps_monitor_local_minimum_free_size_start() == sys::ESP_OK {
                self.monitoring = true;
            }
        }
    }
}
