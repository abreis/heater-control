use crate::task::mqtt;
use alloc::string::ToString;
use core::net::Ipv4Addr;
use embassy_net as net;
use esp_radio::wifi;
use heapless::{String, Vec};
use serde::Deserialize;

/// Combined settings groups.
#[derive(Deserialize)]
pub struct KvConfig {
    pub serial: u64,
    pub board: KvBoardConfig,
    pub net: KvNetConfig,
    pub wifi: KvWifiControllerConfig,
    pub wifi_sta: KvWifiStationConfig,
    pub mqtt: KvMqttConfig,
    pub app: KvAppConfig,
}

//
// App-specific settings.
//

#[derive(Deserialize)]
pub struct KvAppConfig {
    pub temp_sensor_addr: u64,
    // How often to gather and publish system health data.
    pub health_interval_s: Option<u64>,
}

//
// General settings.
//

#[derive(Deserialize)]
pub struct KvBoardConfig {
    pub antenna: Option<AntennaSwitch>,
}
#[derive(Deserialize)]
pub enum AntennaSwitch {
    Onboard,
    External,
}

#[derive(Deserialize)]
#[serde(tag = "method")]
pub enum KvNetConfig {
    Dhcp,
    Static {
        address: Ipv4Addr,
        prefix: u8,
        gateway: Option<Ipv4Addr>,
        dns: Vec<Ipv4Addr, 3>,
    },
}

#[derive(Deserialize)]
pub struct KvWifiControllerConfig {
    pub country: Option<String<2>>,
}

#[derive(Deserialize)]
pub struct KvWifiStationConfig {
    pub ssid: String<32>,
    pub pass: String<63>,
}

#[derive(Deserialize)]
pub struct KvMqttConfig {
    pub host: String<32>,
    pub port: u16,
    pub client_id: String<32>,
    pub device_name: String<16>,
}

//
// Raw config parsers.
//

impl From<KvNetConfig> for net::Config {
    fn from(value: KvNetConfig) -> Self {
        match value {
            KvNetConfig::Dhcp => net::Config::dhcpv4(net::DhcpConfig::default()),
            KvNetConfig::Static {
                address,
                prefix,
                gateway,
                dns,
            } => net::Config::ipv4_static(net::StaticConfigV4 {
                address: net::Ipv4Cidr::new(address, prefix),
                gateway,
                dns_servers: dns,
            }),
        }
    }
}

impl From<KvWifiControllerConfig> for wifi::ControllerConfig {
    fn from(value: KvWifiControllerConfig) -> Self {
        let mut config = wifi::ControllerConfig::default();
        if let Some(country) = value.country {
            let country = country.as_bytes();
            let country = [country[0], country[1]];
            config = config.with_country_info(wifi::CountryInfo::from(country));
        }
        config
    }
}

impl From<KvWifiStationConfig> for wifi::sta::StationConfig {
    fn from(value: KvWifiStationConfig) -> Self {
        wifi::sta::StationConfig::default()
            .with_ssid(value.ssid.as_bytes())
            .with_password(value.pass.to_string())
    }
}

impl From<KvMqttConfig> for mqtt::MqttConfig {
    fn from(value: KvMqttConfig) -> Self {
        mqtt::MqttConfig {
            server_host: value.host,
            server_port: value.port,
            client_id: value.client_id,
            topic_device_name: value.device_name,
        }
    }
}
