mod ambient_weather;
use rust_socketio::asynchronous::Client;
use std::{
    collections::HashMap,
    sync::{LazyLock, RwLock},
    time::Duration,
};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::{sleep, timeout};

use ambient_weather::error::{Error, Result};
use ambient_weather::{RealtimeClient, RealtimeEvent};

use crate::ambient_weather::DeviceDataPoint;

static NEWEST_DATA_MUTEX: LazyLock<RwLock<Option<DeviceDataPoint>>> =
    LazyLock::new(|| RwLock::new(None));
static CONNECTION_STATUS: LazyLock<RwLock<DeviceStatusDto>> =
    LazyLock::new(|| RwLock::new(DeviceStatusDto::Panic));
use std::sync::Arc;

use greenhouse_core::{
    smart_device_dto::{
        Type,
        config::{ConfigRequestDto, TypeOption},
        status::{DeviceStatusDto, DeviceStatusResponseDto},
    },
    smart_device_interface::{
        config::{Config, read_config_file_with_path, update_config_file_with_path},
        device_builder::DeviceBuilder,
        hybrid_device::init_hybrid_router,
    },
};
use serde_derive::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Default)]
struct WeatherStationConfig {
    pub base_url: String,
    pub application_key: String,
    pub api_key: String,
}

#[allow(clippy::needless_return)]
#[tokio::main]
async fn main() {
    // Get config path from command line arguments, default to "./config/config.json"
    let config_path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "./config/input_output_int_saver/config.json".to_string());

    let config: Config<WeatherStationConfig> = match read_config_file_with_path(&config_path) {
        Ok(config) => config,
        Err(_) => {
            let default_config = Config {
                port: 6001,
                datasource_id: "7a224a14-6e07-45a3-91da-b7584a5731c1".to_string(),
                additional_config: WeatherStationConfig {
                    base_url: "http://localhost:8080/".to_string(),
                    application_key: "".to_string(),
                    api_key: "".to_string(),
                },
                scripting_api: None,
            };

            // Create config directory if it doesn't exist
            if let Some(parent) = std::path::Path::new(&config_path).parent()
                && !parent.exists()
            {
                std::fs::create_dir_all(parent).unwrap();
            }

            // Create empty config file if it doesn't exist
            if !std::path::Path::new(&config_path).exists() {
                std::fs::write(&config_path, "{}").unwrap();
            }

            update_config_file_with_path(&default_config, &config_path).unwrap();
            panic!(
                "no config file found, created default config at {config_path} please check config file and try again"
            );
        }
    };

    let base_url = config.additional_config.base_url;
    let application_key = config.additional_config.application_key;
    let api_key = config.additional_config.api_key;

    tokio::spawn(async move {
        if let Err(e) = init_api_scrape(base_url, application_key, api_key).await {
            match e {
                Error::EmitError(e) => {
                    println!("error emitting: {e}");
                }
                Error::ConnectError(e) => {
                    println!("error connecting: {e}");
                }
            }
        }
    });

    let device_service = DeviceBuilder::new_output_device_with_config_path(
        read_handler,
        status_handler,
        config_interceptor_handler,
        &config_path,
        TypeOption::Object,
    )
    .unwrap();
    let router = init_hybrid_router(device_service);

    let url = format!("0.0.0.0:{}", config.port);

    let listener = tokio::net::TcpListener::bind(url).await.unwrap();
    println!("listening on {}", listener.local_addr().unwrap());
    println!("using config file: {config_path}");
    axum::serve(listener, router).await.unwrap();
}

async fn read_handler(_: Arc<Config<WeatherStationConfig>>) -> Type {
    let map: std::sync::RwLockReadGuard<'_, Option<DeviceDataPoint>> =
        NEWEST_DATA_MUTEX.read().unwrap();
    if let Some(data) = map.as_ref() {
        return data.into();
    }
    Type::Object(HashMap::new())
}

async fn status_handler(config: Arc<Config<WeatherStationConfig>>) -> DeviceStatusResponseDto {
    DeviceStatusResponseDto {
        status: {
            let guard = CONNECTION_STATUS.read().unwrap();
            match *guard {
                DeviceStatusDto::Online => DeviceStatusDto::Online,
                DeviceStatusDto::Panic => DeviceStatusDto::Panic,
            }
        },
        datasource_id: config.datasource_id.clone(),
    }
}

async fn config_interceptor_handler(
    config: ConfigRequestDto<WeatherStationConfig>,
    old_config: Arc<Config<WeatherStationConfig>>,
) -> Config<WeatherStationConfig> {
    Config {
        port: old_config.port,
        datasource_id: old_config.datasource_id.clone(),
        additional_config: {
            WeatherStationConfig {
                base_url: config.additional_config.base_url,
                application_key: config.additional_config.application_key,
                api_key: config.additional_config.api_key,
            }
        },
        scripting_api: old_config.scripting_api.clone(),
    }
}

/// Fixed delay between reconnect attempts.
const RECONNECT_INTERVAL: Duration = Duration::from_secs(10);
/// Upper bound for the socket.io handshake. The library has no timeout of its
/// own, so a half-open TCP connection would otherwise hang forever.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Upper bound for emit/disconnect calls on the socket.
const SOCKET_OP_TIMEOUT: Duration = Duration::from_secs(10);
/// If no event arrives for this long, the connection is considered dead even
/// if the library never reported a close/error (the station pushes data
/// roughly every minute).
const INACTIVITY_TIMEOUT: Duration = Duration::from_secs(5 * 60);

async fn init_api_scrape(base_url: String, application_key: String, api_key: String) -> Result<()> {
    loop {
        set_status(DeviceStatusDto::Panic);

        let (base_url, application_key, api_key) =
            (base_url.clone(), application_key.clone(), api_key.clone());
        run_isolated(move || async move {
            run_session(&base_url, &application_key, &api_key).await;
        })
        .await;

        set_status(DeviceStatusDto::Panic);
        println!("reconnecting in {}s...", RECONNECT_INTERVAL.as_secs());
        sleep(RECONNECT_INTERVAL).await;
    }
}

/// Runs a future on its own runtime and shuts that runtime down afterwards.
///
/// rust_socketio spawns its stream poller as a detached task with no abort
/// handle. Shutting down the runtime is the only way to cancel that task (and
/// close its transport) when a graceful disconnect stalls.
async fn run_isolated<F, Fut>(make_future: F)
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = ()>,
{
    let result = tokio::task::spawn_blocking(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("failed to create session runtime");
        rt.block_on(make_future());
        rt.shutdown_background();
    })
    .await;
    if let Err(e) = result {
        println!("session task failed: {e}");
    }
}

/// Runs a single connection session until it disconnects or stalls.
async fn run_session(base_url: &str, application_key: &str, api_key: &str) {
    let connect = RealtimeClient::connect_with_base(base_url, application_key);
    let (socket, mut rx) = match timeout(CONNECT_TIMEOUT, connect).await {
        Ok(Ok(connection)) => connection,
        Ok(Err(e)) => {
            println!("connect failed: {e}");
            return;
        }
        Err(_) => {
            println!("connect timed out after {}s", CONNECT_TIMEOUT.as_secs());
            return;
        }
    };

    let reason = handle_events(&socket, &mut rx, &[api_key.to_string()]).await;
    println!("{reason}; will attempt to reconnect");
    set_status(DeviceStatusDto::Panic);

    // Bounded, because disconnecting a dead socket can hang too.
    if timeout(SOCKET_OP_TIMEOUT, socket.disconnect())
        .await
        .is_err()
    {
        println!("disconnect timed out; aborting session");
    }
}

/// Handles events until the connection should be dropped, and returns why.
async fn handle_events(
    socket: &Client,
    rx: &mut UnboundedReceiver<RealtimeEvent>,
    api_keys: &[String],
) -> &'static str {
    loop {
        let event = match timeout(INACTIVITY_TIMEOUT, rx.recv()).await {
            Ok(Some(event)) => event,
            Ok(None) => return "event channel closed",
            Err(_) => return "no events within the inactivity timeout",
        };

        match event {
            RealtimeEvent::Connected => {
                set_status(DeviceStatusDto::Online);
                let subscribe = RealtimeClient::subscribe(socket, api_keys);
                match timeout(SOCKET_OP_TIMEOUT, subscribe).await {
                    Ok(Ok(())) => println!("subscribed"),
                    Ok(Err(e)) => println!("error subscribing: {e}"),
                    Err(_) => return "subscribe timed out",
                }
            }
            RealtimeEvent::Subscribed(body) => {
                println!(
                    "Subscribed: {} devices, invalid: {:?}",
                    body.device_count, body.invalid_api_keys
                );
                set_status(DeviceStatusDto::Online);
            }
            RealtimeEvent::Data(dp) => {
                println!("data received {dp:?}");
                *NEWEST_DATA_MUTEX.write().unwrap() = Some(dp);
            }
            RealtimeEvent::Disconnected => return "websocket disconnected",
        }
    }
}

fn set_status(new_status: DeviceStatusDto) {
    let mut status = CONNECTION_STATUS.write().unwrap();
    *status = new_status;
}
