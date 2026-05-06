#![no_std]
#![no_main]
#![deny(clippy::mem_forget)]
#![allow(clippy::too_many_arguments)]

extern crate alloc;

mod cpu_usage;
mod heater_state;
mod kvconfig;
mod memlog;
mod shared_flash;
mod task;

use crate::{kvconfig::AntennaSwitch, task::buzzer::BuzzerAction};
use alloc::boxed::Box;
use alloc::format;
use embassy_executor::{SpawnError, Spawner};
use esp_bootloader_esp_idf::ota::OtaImageState;
use esp_bootloader_esp_idf::ota_updater::OtaUpdater;
use esp_bootloader_esp_idf::partitions::PARTITION_TABLE_MAX_LEN;
use esp_hal::clock::CpuClock;
use esp_hal::gpio;
use esp_hal::timer::timg::TimerGroup;
use esp_hal::tsens;
use esp_kvstore::KeyValueStore;
use panic_halt as _;
use shared_flash::{SharedFlash, SharedFlashMutex};

// Default app-descriptor required by the esp-idf bootloader.
esp_bootloader_esp_idf::esp_app_desc!();

#[esp_rtos::main]
async fn main(spawner: Spawner) {
    // let esp_config = esp_hal::Config::default().with_cpu_clock(CpuClock::_80MHz);
    let esp_config = esp_hal::Config::default().with_cpu_clock(CpuClock::_160MHz);
    let peripherals = esp_hal::init(esp_config);

    // Heap allocation. ESP32C6 has 512KB SRAM for its high-speed core.
    // - 64 KiB reclaimed only: safest if heap demand is low
    // - 64 KiB reclaimed + 96 KiB regular: very safe
    // - 64 KiB reclaimed + 128 KiB regular: still comfortable
    // - 64 KiB reclaimed + 160 KiB regular: probably still fine, but we would measure first
    // To measure, print `esp_alloc::HEAP.stats()` after boot and again after Wi‑Fi + MQTT are connected.
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 64 * 1024);
    esp_alloc::heap_allocator!(size: 160 * 1024);
    // esp_alloc::heap_allocator!(size: 224 * 1024);

    let timg0 = TimerGroup::new(peripherals.TIMG0);
    let sw_interrupt =
        esp_hal::interrupt::software::SoftwareInterruptControl::new(peripherals.SW_INTERRUPT);
    esp_rtos::start(timg0.timer0, sw_interrupt.software_interrupt0);
    let rng = esp_hal::rng::Rng::new();

    // Begin measuring CPU usage.
    cpu_usage::init();

    // Initialize an in-memory logger with space for 480 characters.
    let memlog = memlog::init(480);
    memlog.enable_print();
    memlog.info(concat!("init: heater control v", env!("CARGO_PKG_VERSION")));
    memlog.info("init: hardware initialized");

    // Print the cause of the last reset, if any.
    if let Some(reason) = esp_hal::system::reset_reason() {
        memlog.info(format!("init: reset reason: {reason:?}"));
    }

    //
    // XIAO ESP32C6 pinout.
    //

    // A default output config with a 5mA drive strength.
    let output_5ma = gpio::OutputConfig::default().with_drive_strength(gpio::DriveStrength::_5mA);

    let _pin0_unused = peripherals.GPIO0;
    let _pin1_unused = peripherals.GPIO1;
    let _pin2_unused = peripherals.GPIO2;
    // G3+G14 drive the RF switch. Hold G3 low to enable switch control and G14 low to select
    // the onboard antenna (high would select the external U.FL antenna).
    let _pin_rf_switch_ctrl = gpio::Output::new(peripherals.GPIO3, gpio::Level::Low, output_5ma);
    let _pin4_unused = peripherals.GPIO4;
    let _pin5_unused = peripherals.GPIO5;
    let _pin6_unused = peripherals.GPIO6;
    let _pin7_unused = peripherals.GPIO7;
    let _pin8_unused = peripherals.GPIO8;
    let _pin9_unused = peripherals.GPIO9;
    let _pin10_unused = peripherals.GPIO10;
    let _pin11_unused = peripherals.GPIO11;
    let _pin12_unused = peripherals.GPIO12;
    let _pin13_unused = peripherals.GPIO13;
    // Antenna selection (see G3).
    let mut pin_antenna_sel = gpio::Output::new(peripherals.GPIO14, gpio::Level::Low, output_5ma);
    let _pin15_unused = peripherals.GPIO15;
    let _pin16_unused = peripherals.GPIO16;
    let _pin17_unused = peripherals.GPIO17;
    // G18 controls the solid state relay (SSR) through a MOSFET.
    let pin_control_ssr = gpio::Output::new(peripherals.GPIO18, gpio::Level::Low, output_5ma);
    // G19 is the 1Wire bus commanding the DS18B20 temperature sensors, which are phantom-powered.
    let pin_sensor_temp = peripherals.GPIO19;
    // G20 controls the buzzer.
    let pin_buzzer = gpio::Output::new(
        peripherals.GPIO20,
        gpio::Level::Low,
        gpio::OutputConfig::default().with_drive_strength(gpio::DriveStrength::_5mA),
    );
    let _pin21_unused = peripherals.GPIO21;
    let _pin22_unused = peripherals.GPIO22;
    let _pin23_unused = peripherals.GPIO23;

    memlog.info("init: board pinout configured");

    //
    // Shared flash setup.
    let shared_flash = SharedFlashMutex::new(peripherals.FLASH);
    let shared_flash: &'static SharedFlashMutex<_> = Box::leak(Box::new(shared_flash));

    //
    // Configuration settings.
    //
    let mut ptable_buffer = [0u8; PARTITION_TABLE_MAX_LEN];
    let mut kv_flash = SharedFlash::new(shared_flash);
    let mut kvstore = KeyValueStore::new(&mut kv_flash, &mut ptable_buffer).unwrap();
    let kvconfig: kvconfig::KvConfig = {
        // Should be safe to have configs up to 2 KiB in size.
        let mut kv_buffer = alloc::vec![0u8; 2 * 1024];

        let Ok(Some(config)) = kvstore
            .fetch_item::<alloc::string::String>(&mut kv_buffer, &0)
            .await
        else {
            panic!("failed to read config from kvstore")
        };

        ron::Options::default()
            .with_default_extension(ron::extensions::Extensions::IMPLICIT_SOME)
            .from_str(&config)
            .expect("failed to deserialize ron config")
    };

    let board_config = kvconfig.board;
    let net_config = kvconfig.net.into();
    let wifi_controller_config = kvconfig.wifi.into();
    let wifi_station_config = kvconfig.wifi_sta.into();
    let mqtt_config = kvconfig.mqtt.into();
    let app_settings = kvconfig.app;

    memlog.info("init: kvconfig: entries retrieved");
    memlog.info(format!("init: kvconfig: serial {}", kvconfig.serial));

    //
    // OTA operability.
    //

    // Print which partition has been booted.
    {
        use esp_bootloader_esp_idf::partitions::{
            PartitionEntry, PartitionType, read_partition_table,
        };

        let mut ptable_flash = SharedFlash::new(shared_flash);
        let ptable = read_partition_table(&mut ptable_flash, &mut ptable_buffer).unwrap();
        if let Some(PartitionType::App(booted_partition)) = ptable
            .booted_partition()
            .ok()
            .flatten()
            .as_ref()
            .map(PartitionEntry::partition_type)
        {
            memlog.info(format!("init: ptable: booted slot {booted_partition:?}"));
        }
    }

    // Note: OTA state is verified at the end of init.
    let verify_ota_state = || {
        let mut ota_flash = SharedFlash::new(shared_flash);
        let mut ptable_buffer = [0u8; PARTITION_TABLE_MAX_LEN];
        let mut otaupdater = OtaUpdater::new(&mut ota_flash, &mut ptable_buffer).unwrap();
        let ota_msg = if let Ok(ota_state) = otaupdater.current_ota_state() {
            match ota_state {
                OtaImageState::Valid => "slot valid",
                OtaImageState::PendingVerify => {
                    otaupdater
                        .set_current_ota_state(OtaImageState::Valid)
                        .unwrap();
                    "verified new image"
                }
                OtaImageState::Undefined => {
                    otaupdater
                        .set_current_ota_state(OtaImageState::Valid)
                        .unwrap();
                    "state undefined, verified new image"
                }
                OtaImageState::Aborted => "image failed to verify",
                OtaImageState::Invalid => "image rejected itself",
                OtaImageState::New => "bootloader auto rollback disabled",
            }
        } else {
            "invalid state"
        };
        memlog.info(format!("init: ota: {ota_msg}"));
    };

    //
    // Task initialization.
    //

    // Select which antenna to use.
    match board_config.antenna {
        Some(AntennaSwitch::External) => pin_antenna_sel.set_high(),
        None | Some(AntennaSwitch::Onboard) => pin_antenna_sel.set_low(),
    }

    // Set up the WiFi.
    let (wifi_controller, wifi_interfaces) = task::wifi::init(
        peripherals.WIFI,
        wifi_controller_config,
        wifi_station_config,
    )
    .await
    .unwrap();

    // Set up the network stack.
    let (net_stack, net_runner) = task::net::init(wifi_interfaces.station, net_config, rng).await;

    // Get a shareable channel to send buzzer control messages.
    let buzzer_channel = task::buzzer::init();

    // Get a watcher to await changes in temperature sensor readings.
    let tempsensor_watch = task::temp_sensor::init::<3>();

    // Get a watcher to monitor the network interface.
    let netstatus_watch = task::net_monitor::init::<3>();

    // Get a watcher to monitor system health.
    let systemhealth_watch = task::system_health::init::<2>();

    // Get a watcher to notify the SSR controller of a new duty cycle.
    let (ssrcontrol_duty_watch, ssrcontrol_command_pubsub) = task::ssr_control::init::<3, 2, 2>();

    // Allocate a shared heater state.
    let heater_state = heater_state::init(buzzer_channel, memlog);

    // Get a signal to reopen the OTA listener on demand.
    let otalisten_signal = task::ota::init();

    // Set up the internal temperature sensor.
    let onboard_sensor =
        tsens::TemperatureSensor::new(peripherals.TSENS, tsens::Config::default()).unwrap();

    memlog.info("init: tasks initialized");

    //
    // Spawn tasks.
    || -> Result<(), SpawnError> {
        // Run the buzzer controller.
        spawner.spawn(task::buzzer_control(pin_buzzer, buzzer_channel)?);

        // Keep the wifi connected.
        spawner.spawn(task::wifi::wifi_permanent_connection(
            wifi_controller,
            memlog,
        )?);

        // Run the network stack.
        spawner.spawn(task::net::stack_runner(net_runner)?);

        // Monitor the network stack for changes.
        spawner.spawn(task::net_monitor(net_stack, netstatus_watch.dyn_sender())?);

        // Monitor system health.
        spawner.spawn(task::system_health(
            onboard_sensor,
            systemhealth_watch.dyn_sender(),
            app_settings.health_interval_s,
        )?);

        // Execute OTA image updates.
        spawner.spawn(task::ota::run(
            net_stack,
            shared_flash,
            peripherals.SHA,
            otalisten_signal,
            netstatus_watch.dyn_receiver().unwrap(),
            memlog,
        )?);

        // Control the SSR duty cycle.
        spawner.spawn(task::ssr_control::ssr_control(
            pin_control_ssr,
            ssrcontrol_duty_watch.dyn_receiver().unwrap(),
            ssrcontrol_command_pubsub.dyn_subscriber().unwrap(),
        )?);

        // Take a temperature measurement periodically.
        spawner.spawn(task::temp_sensor(
            pin_sensor_temp.into(),
            app_settings.temp_sensor_addr,
            tempsensor_watch.dyn_sender(),
            buzzer_channel,
            memlog,
        )?);

        // Lock the SSR if its temperature exceeds the safety limit.
        spawner.spawn(task::safety::safety(
            tempsensor_watch.dyn_receiver().unwrap(),
            ssrcontrol_command_pubsub.dyn_publisher().unwrap(),
            buzzer_channel,
            memlog,
        )?);

        // Shut the heater off if a remote fails to check in.
        spawner.spawn(heater_state::expire_remote(
            ssrcontrol_duty_watch.dyn_sender(),
            memlog,
            heater_state,
        )?);

        // Spawn the MQTT control task.
        spawner.spawn(task::mqtt::run(
            net_stack,
            mqtt_config,
            shared_flash,
            ssrcontrol_duty_watch.dyn_sender(),
            ssrcontrol_duty_watch.dyn_receiver().unwrap(),
            ssrcontrol_command_pubsub.dyn_subscriber().unwrap(),
            heater_state,
            netstatus_watch.dyn_receiver().unwrap(),
            tempsensor_watch.dyn_receiver().unwrap(),
            systemhealth_watch.dyn_receiver().unwrap(),
            otalisten_signal,
            memlog,
        )?);

        Ok(())
    }()
    .unwrap();

    memlog.info("init: tasks spawned");

    //
    // Check and verify the OTA image state now that init has succeeded.
    verify_ota_state();

    //
    // Play a startup chime.
    // Queue a pattern on buzzer init.
    buzzer_channel
        .send([BuzzerAction::Beep { ms: 100 }].as_ref())
        .await;
}
