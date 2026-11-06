use std::{
    fs::OpenOptions,
    sync::{Arc, Mutex},
    thread::sleep,
    time::Duration,
};

use anyhow::Result;
use jiff::Zoned;
use log::{error, info, trace, warn};
use solaredge_modbus::{MeterClient, SlotNumber};
use thiserror::Error;
use tracing_subscriber::{
    Layer,
    filter::{LevelFilter, Targets},
    fmt,
    fmt::{format::Writer, time::FormatTime},
    layer::SubscriberExt,
    util::SubscriberInitExt,
};

use crate::{
    NrgyError::{ModbusError, OpenEvseError},
    config::SolarEdgeModbusConfig,
    open_evse::{EvseError, OpenEvse},
    poll_thread::PollThread,
    solar_edge::{SolarEdge, SolarEdgeError},
    tesla::{
        DEFAULT_POLL_INTERVAL, TeslaError, TeslaVehicle,
        VERY_SLOW_POLL_INTERVAL,
    },
};

mod config;
mod open_evse;
mod poll_thread;
mod rmp;
mod solar_edge;
mod tesla;
mod units;

const NORMAL_POLL_INTERVAL: u64 = 10;

//
// -- Car charging constants --
//

const MIN_CHARGE_AMPS: u8 = 1;
const MAX_CHARGE_AMPS: u8 = 48;
const URGENT_CHARGE_THRESHOLD: u8 = 20;
const SHOULD_CHARGE_THRESHOLD: u8 = 30;

//
// -- House battery constants
//

/// House battery SoC range mapped to the battery-based charge cap: at or below this, cap is 0.
const BATTERY_CAP_MIN_SOC: u8 = 90;
/// At or above this house battery SoC, the battery-based cap is fully open (MAX_CHARGE_AMPS).
const BATTERY_CAP_MAX_SOC: u8 = 98;

//
// -- Grid constants
//

/// Nominal grid line-to-line voltage, substituted when the grid meter reads ~0V (grid down).
const DEFAULT_GRID_VOLTAGE: f64 = 245.0;
/// Grid output high threshold.  If grid output is above this, add loads.
const HIGH_GRID_THRESHOLD: f64 = 600.0;
/// Grid output low threshold.  If grid output is below this, shed loads.
const LOW_GRID_THRESHOLD: f64 = 150.0;

#[derive(Error, Debug)]
enum NrgyError {
    #[error("Tesla error: {0}")]
    TeslaError(#[from] TeslaError),
    #[error("SolarEdge error: {0}")]
    SolarEdgeError(#[from] SolarEdgeError),
    #[error("Time error: {0}")]
    TimeError(#[from] jiff::Error),
    #[error("OpenEVSE error: {0}")]
    OpenEvseError(#[from] EvseError),
    #[error("Modbus error {0}")]
    ModbusError(#[from] solaredge_modbus::Error),
}

type NrgyResult<T> = std::result::Result<T, NrgyError>;

fn main() -> Result<()> {
    init_logging()?;

    let config = config::load().expect("Failed to load config");
    let vehicle = TeslaVehicle::new(config.tesla, config.photon.clone())?;
    let mut open_evse = OpenEvse::new(config.open_evse.clone());
    let solar_edge = Arc::new(Mutex::new(SolarEdge::new(config.solar_edge)));
    let mut solar_meter = create_modbus_client(&config.solaredge_modbus)?;

    if std::env::args().any(|a| a == "--auth") {
        vehicle.authenticate()?;
        return Ok(());
    }

    let vehicle_thread = PollThread::start(vehicle.clone())?;
    let _solar_thread = PollThread::start(solar_edge.clone())?;

    let poll_interval = NORMAL_POLL_INTERVAL;
    loop {
        vehicle.ensure_ble_bridge();

        match poll(
            &vehicle,
            &vehicle_thread,
            &mut open_evse,
            &mut solar_meter,
            &solar_edge,
        ) {
            Ok(()) => (),
            Err(NrgyError::TeslaError(TeslaError::UreqError(e))) => {
                error!("Tesla request error {e}");
            }
            Err(ModbusError(e)) => {
                error!("Modbus error {e}, restarting Modbus client");
                match create_modbus_client(&config.solaredge_modbus) {
                    Ok(client) => solar_meter = client,
                    Err(e) => error!("Modbus restart failed {e}"),
                }
            }
            Err(OpenEvseError(e)) => {
                error!("EVSE error {e}, restarting OpenEVSE client");
                open_evse = OpenEvse::new(config.open_evse.clone());
            }
            Err(e) => {
                error!("----------> Unhandled Error {e} <-------------")
            }
        }

        sleep(Duration::from_secs(poll_interval));
    }
}

struct LocalTimer;

impl FormatTime for LocalTimer {
    fn format_time(&self, w: &mut Writer<'_>) -> std::fmt::Result {
        write!(w, "{}", Zoned::now().strftime("%Y-%m-%d %H:%M:%S%.3f %Z"))
    }
}

fn init_logging() -> Result<()> {
    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open("nrgy.log")?;

    let filter = |default: LevelFilter| {
        Targets::new()
            .with_target("ureq", LevelFilter::INFO)
            .with_target("rustls", LevelFilter::INFO)
            .with_default(default)
    };

    let stdout_layer = fmt::layer()
        .with_timer(LocalTimer)
        .with_writer(std::io::stdout)
        .with_filter(filter(LevelFilter::INFO));

    let file_layer = fmt::layer()
        .with_timer(LocalTimer)
        .with_ansi(false)
        .with_writer(Arc::new(log_file))
        .with_filter(filter(LevelFilter::TRACE));

    tracing_subscriber::registry()
        .with(stdout_layer)
        .with(file_layer)
        .init();

    Ok(())
}

fn poll(
    vehicle: &Arc<TeslaVehicle>,
    vehicle_thread: &PollThread,
    open_evse: &mut OpenEvse,
    solar_meter: &mut MeterClient,
    solar_edge: &Arc<Mutex<SolarEdge>>,
) -> NrgyResult<()> {
    if !open_evse.plugged_in()? {
        vehicle_thread.set_interval(VERY_SLOW_POLL_INTERVAL);
        info!("Not plugged in");
        return Ok(());
    } else {
        vehicle_thread.set_interval(DEFAULT_POLL_INTERVAL);
    }

    let now = Zoned::now();
    if now.hour() > 22 || now.hour() < 8 {
        vehicle_thread.set_interval(VERY_SLOW_POLL_INTERVAL);
    }

    let (charging_amps, _voltage) = open_evse.charging_current_and_voltage()?;
    if vehicle.is_full() && charging_amps == 0.0 {
        vehicle_thread.set_interval(VERY_SLOW_POLL_INTERVAL);
        info!("Vehicle is full");
        return Ok(());
    }
    let charging_amps = charging_amps.min(MAX_CHARGE_AMPS as f64);

    let soc = vehicle.battery_soc();
    let (grid_export, voltage) = solar_meter.grid_power_and_voltage()?;
    let (grid_export, voltage) = if voltage.abs() < 1.0 {
        warn!(
            "Grid voltage reads {voltage:.1}V; grid appears to be down. \
             Assuming abundant export and defaulting voltage to {DEFAULT_GRID_VOLTAGE}V."
        );
        (1.1 * HIGH_GRID_THRESHOLD, DEFAULT_GRID_VOLTAGE)
    } else {
        (grid_export, voltage)
    };

    let house_soc = solar_edge.lock().unwrap().power_flow.battery_soc;
    let house_soc = house_soc.unwrap_or(0);

    let now = Zoned::now();
    let might_use_peak = house_soc < 30
        || (house_soc < 60 && (now.hour() > 12 || now.hour() < 22));
    info!(
        "Vehicle: {soc} House: {house_soc} Charging: {charging_amps:.1} Grid: {grid_export:.1} {}",
        if might_use_peak { "Might peak" } else { "" }
    );

    let charge_amps = if soc < URGENT_CHARGE_THRESHOLD {
        warn!(
            "SoC {soc} below {URGENT_CHARGE_THRESHOLD}.  Urgently need to charge."
        );
        MAX_CHARGE_AMPS
    } else if soc < SHOULD_CHARGE_THRESHOLD && !might_use_peak {
        info!("SoC {soc} below {SHOULD_CHARGE_THRESHOLD}.  Should charge.");
        MAX_CHARGE_AMPS
    } else {
        let battery_cap = battery_charge_cap(house_soc);
        let grid_cap = excess_amps(charging_amps, grid_export, voltage)?;
        let charge_amps = battery_cap.min(grid_cap);
        info!(
            "House cap {battery_cap}A. Grid cap {grid_cap}A. Charging at {charge_amps}A."
        );
        charge_amps
    };

    if charge_amps >= MIN_CHARGE_AMPS {
        if charging_amps < 2.0 {
            trace!("Starting charging");
            vehicle.charge_start()?;
        }
        trace!("Setting charging amps to {charge_amps}");
        vehicle.set_charging_amps(charge_amps)?;
    } else if charging_amps > 0.0 {
        trace!("Excess is {charge_amps}, stop charging.");
        vehicle.charge_stop()?;
    }
    Ok(())
}

/// Charge cap driven by house battery SoC alone: 0 at/below `BATTERY_CAP_MIN_SOC`, ramping
/// linearly up to `MAX_CHARGE_AMPS` at/above `BATTERY_CAP_MAX_SOC`. This is the only cap that
/// still applies once the grid is down and `excess_amps` can no longer see a real signal.
fn battery_charge_cap(soc: u8) -> u8 {
    if soc <= BATTERY_CAP_MIN_SOC {
        0
    } else if soc >= BATTERY_CAP_MAX_SOC {
        MAX_CHARGE_AMPS
    } else {
        const RANGE: u32 = (BATTERY_CAP_MAX_SOC - BATTERY_CAP_MIN_SOC) as u32;
        let progress = (soc - BATTERY_CAP_MIN_SOC) as u32;
        ((progress * MAX_CHARGE_AMPS as u32) / RANGE) as u8
    }
}

fn excess_amps(
    charging_amps: f64,
    grid_export: f64,
    voltage: f64,
) -> NrgyResult<u8> {
    let car_power = charging_amps * voltage;

    if grid_export < LOW_GRID_THRESHOLD {
        let delta_watts = LOW_GRID_THRESHOLD - grid_export + 500.0;
        let new_watts = (car_power - delta_watts).max(0.0);
        let new_amps = (new_watts / voltage).floor() as u8;
        if charging_amps as u8 != new_amps {
            info!(
                "{grid_export:.0} < {LOW_GRID_THRESHOLD}, reducing from {car_power:.0}W \
                 ({charging_amps:.1}A) to {new_watts:.0}W ({new_amps}A)."
            );
        }
        return Ok(new_amps);
    } else if grid_export < HIGH_GRID_THRESHOLD {
        info!(
            "{LOW_GRID_THRESHOLD:.0}W <= {grid_export:.0}W <= {HIGH_GRID_THRESHOLD:.0}, staying \
             at {charging_amps:.0}"
        );
        return Ok(charging_amps as u8);
    } else {
        let excess_power = grid_export + car_power - LOW_GRID_THRESHOLD;
        let excess_amps = excess_power / voltage;
        let new_amps = ((charging_amps + (excess_amps - charging_amps) / 1.75)
            as u8)
            .clamp(0, MAX_CHARGE_AMPS);

        info!(
            "Excess power {excess_power:.0}W ({excess_amps:.1}A). Adjust from \
         {charging_amps:.1}A to new amps {new_amps}",
        );

        Ok(new_amps)
    }
}

fn create_modbus_client(
    config: &SolarEdgeModbusConfig,
) -> NrgyResult<MeterClient> {
    Ok(MeterClient::new(
        &config.host,
        config.port,
        config.device_id,
        match config.slot {
            1 => SlotNumber::One,
            2 => SlotNumber::Two,
            3 => SlotNumber::Three,
            _ => panic!("Invalid SolarEdge modbus meter slot {}", config.slot),
        },
    )?)
}
