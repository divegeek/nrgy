use log::info;
use serde::Deserialize;
use std::fs;
use std::path::PathBuf;

#[derive(Deserialize)]
pub struct Config {
    pub tesla: TeslaConfig,
    #[expect(unused)]
    pub solar_edge: SolarEdgeConfig,
    pub open_evse: OpenEvseConfig,
    pub solaredge_modbus: SolarEdgeModbusConfig,
    pub photon: Option<PhotonConfig>,
}

#[derive(Deserialize, Debug, Clone)]
pub struct PhotonConfig {
    pub host: String,
    pub port: u16,
}

#[derive(Deserialize, Debug, Default, Clone)]
pub struct TeslaConfig {
    pub client_id: String,
    pub client_secret: String,
    pub vin: String,
    pub private_key: String,
    pub access_token: Option<String>,
    pub refresh_token: Option<String>,
}

#[expect(unused)]
#[derive(Debug, Deserialize, Default)]
pub struct SolarEdgeConfig {
    pub site_id: u32,
    pub api_key: String,
}

#[derive(Debug, Deserialize, Default)]
pub struct SolarEdgeModbusConfig {
    pub host: String,
    pub port: u16,
    pub device_id: u8,
    pub slot: u8,
}

#[derive(Deserialize, Clone)]
pub struct OpenEvseConfig {
    pub hostname: String,
    pub username: Option<String>,
    pub password: Option<String>,
}

pub fn load() -> Result<Config, Box<dyn std::error::Error>> {
    let path = config_path();
    info!("Reading config from {path:?}");
    let text = fs::read_to_string(&path)
        .map_err(|e| format!("Failed to read {}: {}", path.display(), e))?;
    let config = toml::from_str(&text)?;
    Ok(config)
}

pub fn config_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".config")
        .join("nrgy")
        .join("config.toml")
}
