#![no_std]
#![no_main]
#![deny(
    clippy::mem_forget,
    reason = "mem::forget is generally not safe to do with esp_hal types, especially those \
    holding buffers for the duration of a data transfer."
)]

use core::net::{IpAddr, SocketAddr};

use defmt::{Debug2Format, error, info};
use embassy_executor::Spawner;
use embassy_net::StackResources;
use embassy_net::udp::{PacketMetadata, UdpSocket};
use embassy_time::{Duration, Timer};
use esp_hal::rtc_cntl::Rtc;
use esp_hal::{clock::CpuClock, rng::Rng};
use esp_hal::timer::timg::TimerGroup;
use esp_radio::wifi::{ModeConfig, WifiEvent, WifiStaState};
use problem::ble_bas_peripheral::START_WIFI;
use smoltcp::wire::DnsQueryType;
use sntpc::{NtpContext, NtpTimestampGenerator, get_time};
use {esp_backtrace as _, esp_println as _};

extern crate alloc;


macro_rules! mk_static {
    ($t:ty,$val:expr) => {{
        static STATIC_CELL: static_cell::StaticCell<$t> = static_cell::StaticCell::new();
        #[deny(unused_attributes)]
        let x = STATIC_CELL.uninit().write(($val));
        x
    }};
}

const TIMEZONE: jiff::tz::TimeZone = jiff::tz::get!("UTC");
const NTP_SERVER: &str = "pool.ntp.org";

/// Microseconds in a second
const USEC_IN_SEC: u64 = 1_000_000;

#[derive(Clone, Copy)]
struct Timestamp<'a> {
    rtc: &'a Rtc<'a>,
    current_time_us: u64,
}

impl NtpTimestampGenerator for Timestamp<'_> {
    fn init(&mut self) {
        self.current_time_us = self.rtc.current_time_us();
    }

    fn timestamp_sec(&self) -> u64 {
        self.current_time_us / 1_000_000
    }

    fn timestamp_subsec_micros(&self) -> u32 {
        (self.current_time_us % 1_000_000) as u32
    }
}

// This creates a default app-descriptor required by the esp-idf bootloader.
// For more information see: <https://docs.espressif.com/projects/esp-idf/en/stable/esp32/api-reference/system/app_image_format.html#application-description>
esp_bootloader_esp_idf::esp_app_desc!();

#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    // generator version: 0.6.0

    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);
    let rtc = Rtc::new(peripherals.LPWR);

    esp_alloc::heap_allocator!(#[unsafe(link_section = ".dram2_uninit")] size: 98767);
    // COEX needs more RAM - so we've added some more
    esp_alloc::heap_allocator!(size: 64 * 1024);

    let timg0 = TimerGroup::new(peripherals.TIMG0);
    esp_rtos::start(timg0.timer0);

    info!("Embassy initialized!");

    let radio_init = esp_radio::init().expect("Failed to initialize Wi-Fi/BLE controller");
    let radio_init = mk_static!(esp_radio::Controller, radio_init);
    
    spawner.must_spawn(wifi_work(peripherals.WIFI, radio_init, rtc));
    spawner.must_spawn(ble::ble_work(peripherals.BT, radio_init));

    loop {
        let sta_state = esp_radio::wifi::sta_state();
        info!("sta_state: {}", sta_state);
        Timer::after(Duration::from_secs(10)).await;
    }

    // for inspiration have a look at the examples at https://github.com/esp-rs/esp-hal/tree/esp-hal-v1.0.0-rc.1/examples/src/bin
}

mod ble {

    use embassy_time::Timer;
    use esp_radio::ble::controller::BleConnector;
    use trouble_host::prelude::*;
    
    #[embassy_executor::task]
    pub async fn ble_work(bt: esp_hal::peripherals::BT<'static>, radio_controller: &'static esp_radio::Controller<'static>) {
        let config = esp_radio::ble::Config::default()
            .with_max_connections(1)
            ;
        // find more examples https://github.com/embassy-rs/trouble/tree/main/examples/esp32
        let transport= BleConnector::new(radio_controller, bt, config).unwrap();
        let ble_controller = ExternalController::<_, 20>::new(transport);
        Timer::after_secs(30).await;

        problem::ble_bas_peripheral::run(ble_controller).await;

        loop {
            Timer::after_secs(30).await;
        }
    }
}

#[embassy_executor::task]
async fn wifi_work(wifi: esp_hal::peripherals::WIFI<'static>, radio_controller: &'static esp_radio::Controller<'static>, rtc: Rtc<'static> ) {
    let config = esp_radio::wifi::Config::default()
        // .with_country_code(CountryInfo::from(*b"US"))
        .with_power_save_mode(esp_radio::wifi::PowerSaveMode::None)
        .with_static_rx_buf_num(16)
        .with_dynamic_rx_buf_num(64)
        .with_dynamic_tx_buf_num(64)
        .with_ampdu_tx_enable(true)
        .with_ampdu_rx_enable(true)
        .with_rx_ba_win(30)
        ;
    let (wifi_controller, wifi_interfaces) = esp_radio::wifi::new(radio_controller, wifi, config).unwrap();

    let wifi_interface = wifi_interfaces.sta;

    let config = embassy_net::Config::dhcpv4(Default::default());

    let rng = Rng::new();
    let seed = (rng.random() as u64) << 32 | rng.random() as u64;

    // Init network stack
    let (stack, runner) = embassy_net::new(
        wifi_interface,
        config,
        mk_static!(StackResources<3>, StackResources::<3>::new()),
        seed,
    );

    let spawner = unsafe {
        Spawner::for_current_executor().await
    };

    spawner.must_spawn(connection(wifi_controller));
    spawner.must_spawn(net_task(runner));

    let mut rx_meta = [PacketMetadata::EMPTY; 16];
    let mut rx_buffer = [0; 4096];
    let mut tx_meta = [PacketMetadata::EMPTY; 16];
    let mut tx_buffer = [0; 4096];

    loop {
        if stack.is_link_up() {
            break;
        }
        Timer::after(Duration::from_millis(500)).await;
    }

    info!("Waiting to get IP address...");
    loop {
        if let Some(config) = stack.config_v4() {
            info!("Got IP: {}", config.address);
            break;
        }
        Timer::after(Duration::from_millis(500)).await;
    }

    let ntp_addrs = stack.dns_query(NTP_SERVER, DnsQueryType::A).await.unwrap();

    if ntp_addrs.is_empty() {
        panic!("Failed to resolve DNS. Empty result");
    }

    let mut socket = UdpSocket::new(
        stack,
        &mut rx_meta,
        &mut rx_buffer,
        &mut tx_meta,
        &mut tx_buffer,
    );

    socket.bind(123).unwrap();

    // Display initial Rtc time before synchronization
    let now = jiff::Timestamp::from_microsecond(rtc.current_time_us() as i64).unwrap();
    info!("Rtc: {}",  now.as_second());

    loop {
        let addr: IpAddr = ntp_addrs[0].into();
        let result = get_time(
            SocketAddr::from((addr, 123)),
            &socket,
            NtpContext::new(Timestamp {
                rtc: &rtc,
                current_time_us: 0,
            }),
        )
        .await;

        match result {
            Ok(time) => {
                // Set time immediately after receiving to reduce time offset.
                rtc.set_current_time_us(
                    (time.sec() as u64 * USEC_IN_SEC)
                        + ((time.sec_fraction() as u64 * USEC_IN_SEC) >> 32),
                );

                // Compare RTC to parsed time
                esp_println::println!(
                    "Response: {:?}\nTime: {}\nRtc : {}",
                    time,
                    // Create a Jiff Timestamp from seconds and nanoseconds
                    jiff::Timestamp::from_second(time.sec() as i64)
                        .unwrap()
                        .checked_add(
                            jiff::Span::new()
                                .nanoseconds((time.seconds_fraction as i64 * 1_000_000_000) >> 32),
                        )
                        .unwrap()
                        .to_zoned(TIMEZONE),
                    jiff::Timestamp::from_microsecond(rtc.current_time_us() as i64)
                        .unwrap()
                        .to_zoned(TIMEZONE)
                );
            }
            Err(e) => {
                error!("Error getting time: {:?}", Debug2Format(&e));
            }
        }

        Timer::after(Duration::from_secs(10)).await;
    }

}

#[embassy_executor::task]
async fn connection(mut controller: esp_radio::wifi::WifiController<'static>) {
    info!("start connection task");
    info!("Device capabilities: {:?}", controller.capabilities());
    let mut start = START_WIFI.receiver().unwrap();
    let mut mode_config: Option<ModeConfig> = None;
    loop {
        if esp_radio::wifi::sta_state() == WifiStaState::Connected {
            // wait until we're no longer connected
            controller.wait_for_event(WifiEvent::StaDisconnected).await;
            Timer::after(Duration::from_millis(5000)).await
        }
        if !matches!(controller.is_started(), Ok(true)) {
            let res = controller.set_mode(esp_radio::wifi::WifiMode::Sta);
            if let Err(e) = res {
                error!("problem setting mode! {}", e);
            }
            // let client_config = ModeConfig::Client(
            //     ClientConfig::default()
            //         .with_ssid(SSID.into())
            //         .with_password(PASSWORD.into()),
            // );
            // controller.set_config(&client_config).unwrap();

            info!("Starting wifi");
            controller.start_async().await.unwrap();
            info!("Wifi started!");

            info!("Scan");
            let scan_config = esp_radio::wifi::ScanConfig::default().with_max(10);
            let result = controller
                .scan_with_config_async(scan_config)
                .await
                .unwrap();
            for ap in result {
                info!("{:?}", ap);
            }
        }

        if let Some(ref cfg) = mode_config {
            info!("attempt to stop wifi before setting config.");
            match controller.stop_async().await {
                Ok(_) => info!("Wifi Stopped."),
                Err(e) => error!("Error stopping wifi: {}", e),
            }

            info!("Setting wifi config");
            match controller.set_config(cfg) {
                Ok(_) => info!("Configured: {}", cfg),
                Err(e) => error!("Unable to configure! {}", e),
            }

            info!("Starting wifi");
            match controller.start_async().await {
                Ok(_) => info!("Wifi started!"),
                Err(e) => error!("Error starting wifi: {}", e),
            }

            info!("About to connect...{}", cfg);
            match controller.connect_async().await {
                Ok(_) => info!("Wifi connected!"),
                Err(e) => {
                    info!("Failed to connect to wifi: {:?}", e);
                    Timer::after(Duration::from_millis(5000)).await
                }
            }
        } else {
            let client_config = start.get().await;
            info!("received config from BLE!");
            mode_config = Some(ModeConfig::Client(client_config));
        }
        Timer::after(Duration::from_secs(1)).await;
    }
}

#[embassy_executor::task]
async fn net_task(mut runner: embassy_net::Runner<'static, esp_radio::wifi::WifiDevice<'static>  >) {
    runner.run().await
}
