use crate::{
    heater_state::SharedState,
    kvconfig::KvConfig,
    memlog::SharedLogger,
    shared_flash::{SharedFlash, SharedFlashMutex},
    task::{
        net_monitor::NetStatusDynReceiver,
        ota::OtaListenSignal,
        ssr_control::{SsrCommandSubscriber, SsrDutyDynReceiver, SsrDutyDynSender},
        system_health::SystemHealthDynReceiver,
        temp_sensor::TempSensorDynReceiver,
    },
};
use alloc::{
    format,
    string::{String, ToString},
    vec::Vec,
};
use embassy_net::{IpEndpoint, dns::DnsQueryType, tcp::TcpSocket};
use embassy_sync::{blocking_mutex::raw::NoopRawMutex, channel, pubsub::WaitResult};
use embassy_time::{Duration, Instant, Timer};
use esp_bootloader_esp_idf::partitions::PARTITION_TABLE_MAX_LEN;
use esp_kvstore::KeyValueStore;
use esp_storage::FlashStorage;
use mountain_mqtt::{
    client::{
        Client, ClientError, ClientNoQueue, ClientReceivedEvent, ConnectionSettings, EventHandler,
        EventHandlerError,
    },
    client_state::ClientStateError,
    data::{
        property::{Property, PublishProperty},
        quality_of_service::QualityOfService,
        string_pair::StringPair,
    },
    embedded_io_async::ConnectionEmbedded,
    packets::connect::Will,
};
use topic::{Topic, TopicTable};

const MQTT_PING_INTERVAL: Duration = Duration::from_secs(20);
const MQTT_TIMEOUT_MS: u32 = 5000;
const MQTT_PROPERTIES: usize = 16;
// Largest kvstore configuration we accept.
const CONFIG_BUFFER_SIZE: usize = 2 * 1024;
// Max number of missed memlog entries to republish.
const MEMLOG_LOOKBACK_LIMIT: usize = 20;
// Periodically republish the current duty when no duty updates are received.
const MQTT_DUTY_TIMEOUT: Duration = Duration::from_secs(60);

// A channel to send kvstore configurations back to the main loop for publishing.
const CONFIG_CHANNEL_CAPACITY: usize = 1;
type ConfigChannel = channel::Channel<NoopRawMutex, Vec<u8>, CONFIG_CHANNEL_CAPACITY>;
type ConfigSender<'c> = channel::Sender<'c, NoopRawMutex, Vec<u8>, CONFIG_CHANNEL_CAPACITY>;

/// Topics to subscribe to when connected.
const SUBSCRIBE_TOPICS: &[Topic] = &[
    Topic::DutySet,
    Topic::ConfigSet,
    Topic::ConfigGet,
    Topic::OtaOpen,
    Topic::Reset,
];

pub struct MqttConfig {
    pub server_host: heapless::String<32>,
    pub server_port: u16,
    pub client_id: heapless::String<32>,
    pub topic_device_name: heapless::String<16>,
}

mod topic {
    use alloc::{format, string::String, vec::Vec};
    use strum::{EnumCount, VariantNames};

    const MQTT_TOPIC_ROOT: &str = "devices/heater";

    #[derive(Clone, Copy, strum::EnumCount, strum::VariantNames)]
    #[repr(usize)]
    pub enum Topic {
        // MQTT status (online/offline) with LWT.
        #[strum(serialize = "status")]
        Status,

        // KV configuration entries.
        #[strum(serialize = "config")]
        Config,
        #[strum(serialize = "config/set")]
        ConfigSet,
        #[strum(serialize = "config/get")]
        ConfigGet,

        // Set and read the duty cycle of the SSR.
        #[strum(serialize = "duty")]
        Duty,
        #[strum(serialize = "duty/set")]
        DutySet,

        // SSR lock/unlock updates.
        #[strum(serialize = "ssr")]
        Ssr,

        // Case temperature sensor.
        #[strum(serialize = "temp/case")]
        TempCase,

        // Open an OTA update window.
        #[strum(serialize = "ota/open")]
        OtaOpen,

        // Reset the controller.
        #[strum(serialize = "reset")]
        Reset,

        // Network interface updates.
        #[strum(serialize = "net")]
        Net,

        // System health updates.
        #[strum(serialize = "health")]
        Health,

        // Log entries.
        #[strum(serialize = "log")]
        Log,

        // Heater controller state updates.
        #[strum(serialize = "state")]
        State,
    }

    pub struct TopicTable {
        values: [String; Topic::COUNT],
    }

    impl TopicTable {
        pub fn build(device_name: &str) -> Self {
            Self {
                values: Topic::VARIANTS
                    .iter()
                    .map(|topic| format!("{MQTT_TOPIC_ROOT}/{device_name}/{topic}"))
                    .collect::<Vec<String>>()
                    .try_into()
                    .unwrap(),
            }
        }
    }

    impl core::ops::Index<Topic> for TopicTable {
        type Output = str;
        fn index(&self, topic: Topic) -> &Self::Output {
            self.values[topic as usize].as_str()
        }
    }
}

//
// Broker connection.
//

struct MqttDelay;
impl mountain_mqtt::client::Delay for MqttDelay {
    async fn delay_us(&mut self, us: u32) {
        Timer::after_micros(us as u64).await
    }
}

type MqttClient<'a> = ClientNoQueue<
    'a,
    ConnectionEmbedded<TcpSocket<'a>>,
    MqttDelay,
    MqttHandler<'a>,
    MQTT_PROPERTIES,
>;

#[embassy_executor::task]
pub async fn run(
    stack: embassy_net::Stack<'static>,
    config: MqttConfig,
    shared_flash: &'static SharedFlashMutex<FlashStorage<'static>>,
    ssrcontrol_duty_sender: SsrDutyDynSender,
    mut ssrcontrol_duty_receiver: SsrDutyDynReceiver,
    mut ssrcontrol_command_subscriber: SsrCommandSubscriber,
    heater_state: SharedState,
    mut netstatus_receiver: NetStatusDynReceiver,
    mut tempsensor_receiver: TempSensorDynReceiver,
    mut systemhealth_receiver: SystemHealthDynReceiver,
    otalisten_signal: &'static OtaListenSignal,
    memlog: SharedLogger,
) {
    let topics = TopicTable::build(&config.topic_device_name);
    let config_channel = ConfigChannel::new();

    // Enable log watching and get a receiver.
    memlog.enable_watch();
    let mut logwatch_receiver = memlog.watch().unwrap();
    let mut last_log_published = Instant::MIN;

    // Enable heater controller state watching and get a receiver.
    let mut heater_state_receiver = {
        let mut state = heater_state.lock().await;
        state.enable_watch();
        state.watch().unwrap()
    };

    //
    // Connect loop.
    //

    let mut rx_buffer = [0u8; 1024];
    let mut tx_buffer = [0u8; 1024];
    let mut mqtt_buffer = [0u8; 2048];

    // We continue this loop if the mqtt client is disconnected or failed to connect.
    'connect: loop {
        // Short pause before the first connection and any reconnection attempts.
        Timer::after_secs(5).await;

        // Wait for the network to be up and running.
        while !stack.is_config_up() {
            Timer::after(Duration::from_millis(500)).await;
        }

        //
        // Resolve the broker hostname.
        let Ok(Some(broker_addr)) = stack
            .dns_query(&config.server_host, DnsQueryType::A)
            .await
            .map(|mut v| v.pop())
        else {
            memlog.warn("mqtt: hostname: failed to resolve");
            continue 'connect;
        };

        //
        // Open a TCP socket to the broker.
        let mut socket = TcpSocket::new(stack, &mut rx_buffer, &mut tx_buffer);
        if let Err(error) = socket
            .connect(IpEndpoint::new(broker_addr, config.server_port))
            .await
        {
            memlog.warn(format!("mqtt: failed to connect to broker: {error:?}"));
            continue 'connect;
        }

        //
        // Attempt an MQTT connection.
        let connect_catch: Result<MqttClient, ClientError> = async {
            let delay = MqttDelay;
            let event_handler = MqttHandler {
                topics: &topics,
                shared_flash,
                config_sender: config_channel.sender(),
                ssrcontrol_duty_sender: ssrcontrol_duty_sender.clone(),
                heater_state,
                otalisten_signal,
                memlog,
            };

            // Create an MQTT client.
            let mqtt_conn = ConnectionEmbedded::new(socket);
            let mut mqtt_client = ClientNoQueue::new(
                mqtt_conn,
                &mut mqtt_buffer,
                delay,
                MQTT_TIMEOUT_MS,
                event_handler,
            );

            // // PayloadFormatIndicator '0' -> unspecified byte stream
            // // PayloadFormatIndicator '1' -> UTF-8 encoded payload
            // let mut will_properties: heapless::Vec<_, 1> = heapless::Vec::new();
            // will_properties
            //     .push(WillProperty::PayloadFormatIndicator(
            //         PayloadFormatIndicator::new(1),
            //     ))
            //     .unwrap();

            // Set up a LWT marking the client as offline if it is disconnected.
            let will = Will::new(
                QualityOfService::Qos1,
                true,
                &topics[Topic::Status],
                "offline".as_bytes(),
                heapless::Vec::<_, 0>::new(),
            );

            // Open the MQTT connection.
            mqtt_client
                .connect_with_will(
                    &ConnectionSettings::unauthenticated(&config.client_id),
                    Some(will),
                )
                .await?;

            // Publish an 'online' status.
            mqtt_client
                .publish(
                    &topics[Topic::Status],
                    "online".as_bytes(),
                    QualityOfService::Qos1,
                    true,
                )
                .await?;

            Ok(mqtt_client)
        }
        .await;

        let mut mqtt_client = match connect_catch {
            Ok(client) => client,
            Err(error) => {
                // Something went wrong, retry the connection steps.
                memlog.warn(format!("mqtt: failed to initialize: {error}"));
                continue 'connect;
            }
        };

        // Subscribe to topics.
        memlog.info("mqtt: subscribing to topics");
        for sub_topic in SUBSCRIBE_TOPICS {
            if mqtt_client
                .subscribe(&topics[*sub_topic], QualityOfService::Qos1)
                .await
                .is_err()
            {
                // Something went wrong, retry the connection.
                continue 'connect;
            }
        }

        // Connected.
        memlog.info("mqtt: connected");

        //
        // Main loop.
        //

        // We continue this loop if the mqtt client throws an error but did not disconnect.
        'main: loop {
            let catch: Result<(), ClientError> = async {
                let mut ping_fut = Timer::after(MQTT_PING_INTERVAL);
                // Poor API design of mountain-mqtt forces us to poll periodically.
                let mut poll_fut = Timer::after_secs(1);

                let mut duty_periodic_fut = Timer::after(MQTT_DUTY_TIMEOUT);

                '_select: loop {
                    let duty_fut = ssrcontrol_duty_receiver.changed();
                    let ssrcmd_fut = ssrcontrol_command_subscriber.next_message();
                    let temp_fut = tempsensor_receiver.changed();
                    let config_fut = config_channel.receive();
                    let net_fut = netstatus_receiver.changed();
                    let health_fut = systemhealth_receiver.changed();
                    let log_fut = logwatch_receiver.changed();
                    let state_fut = heater_state_receiver.changed();

                    embassy_infinite_futures::generate_select!(11);
                    match select11(
                        duty_fut,
                        &mut duty_periodic_fut,
                        ssrcmd_fut,
                        temp_fut,
                        config_fut,
                        net_fut,
                        health_fut,
                        log_fut,
                        state_fut,
                        &mut ping_fut,
                        &mut poll_fut,
                    )
                    .await
                    {
                        // Publish duty updates.
                        Either::Future1(duty) => {
                            mqtt_client
                                .publish(
                                    &topics[Topic::Duty],
                                    duty.to_string().as_bytes(),
                                    QualityOfService::Qos0,
                                    false,
                                )
                                .await?;

                            // Reset the duty periodic timer.
                            duty_periodic_fut = Timer::after(MQTT_DUTY_TIMEOUT);
                        }

                        // Publish the current duty if no updates were issued recently.
                        Either::Future2(_timeout) => {
                            if let Some(duty) = ssrcontrol_duty_receiver.try_get() {
                                mqtt_client
                                    .publish(
                                        &topics[Topic::Duty],
                                        duty.to_string().as_bytes(),
                                        QualityOfService::Qos0,
                                        false,
                                    )
                                    .await?;
                            }

                            // Reset the duty periodic timer.
                            duty_periodic_fut = Timer::after(MQTT_DUTY_TIMEOUT);
                        }

                        // Publish SSR commands.
                        Either::Future3(ssr_cmd) => {
                            if let WaitResult::Message(cmd) = ssr_cmd {
                                mqtt_client
                                    .publish(
                                        &topics[Topic::Ssr],
                                        format!("{cmd:?}").as_bytes(),
                                        QualityOfService::Qos0,
                                        false,
                                    )
                                    .await?;
                            }
                        }

                        // Publish case temperature sensor readings.
                        Either::Future4(sensor_data) => {
                            if let Ok(temp) = sensor_data.temperature {
                                mqtt_client
                                    .publish(
                                        &topics[Topic::TempCase],
                                        temp.to_string().as_bytes(),
                                        QualityOfService::Qos0,
                                        false,
                                    )
                                    .await?;
                            }
                        }

                        // Publish config snapshots requested or confirmed by the handler.
                        Either::Future5(config) => {
                            mqtt_client
                                .publish(
                                    &topics[Topic::Config],
                                    config.as_slice(),
                                    QualityOfService::Qos0,
                                    false,
                                )
                                .await?;
                        }

                        // Publish network status updates.
                        Either::Future6(net) => {
                            mqtt_client
                                .publish(
                                    &topics[Topic::Net],
                                    format!("{net:?}").as_bytes(),
                                    QualityOfService::Qos0,
                                    false,
                                )
                                .await?;
                        }

                        // Publish system health updates.
                        Either::Future7(health) => {
                            // Note: needs to be increased if SystemHealth grows.
                            let mut json_buffer = [0u8; 64];

                            if let Ok(len) = serde_json_core::to_slice(&health, &mut json_buffer) {
                                mqtt_client
                                    .publish(
                                        &topics[Topic::Health],
                                        &json_buffer[..len],
                                        QualityOfService::Qos0,
                                        false,
                                    )
                                    .await?;
                            }
                        }

                        // Publish logs.
                        Either::Future8(_log) => {
                            // This looks back and attempts to publish logs we've missed, up to `MEMLOG_LOOKBACK_LIMIT`. It keeps the `.records()` borrow from slipping into the await point, and works only one record at a time to keep memory use low.
                            let mut published = 0;
                            while published < MEMLOG_LOOKBACK_LIMIT
                                && let Some(record) = {
                                    let records = memlog.records();
                                    records
                                        .iter()
                                        .rev()
                                        .find(|record| record.instant > last_log_published)
                                        .cloned()
                                }
                            {
                                mqtt_client
                                    .publish(
                                        &topics[Topic::Log],
                                        format!("{record}").as_bytes(),
                                        QualityOfService::Qos0,
                                        false,
                                    )
                                    .await?;

                                last_log_published = record.instant;
                                published += 1;
                            }
                        }

                        // Publish heater controller state updates.
                        Either::Future9(controller) => {
                            mqtt_client
                                .publish(
                                    &topics[Topic::State],
                                    format!("{controller:?}").as_bytes(),
                                    QualityOfService::Qos0,
                                    false,
                                )
                                .await?;
                        }

                        // Periodically send a ping to the server.
                        Either::Future10(_ping) => {
                            mqtt_client.send_ping().await?;
                            ping_fut = Timer::after(MQTT_PING_INTERVAL);
                        }

                        // Periodic poll for MQTT messages.
                        Either::Future11(_trigger) => {
                            mqtt_client.poll(false).await?;
                            poll_fut = Timer::after_secs(1);
                        }
                    }
                } // 'select loop
            }
            .await; // async catch

            if let Err(error) = catch {
                use ClientError::*;
                use ClientStateError::*;

                match error {
                    // These errors should trigger reconnection or we might end up in an endless 'main loop.
                    ClientError::PacketWrite(_)
                    | ClientError::PacketRead(_)
                    | TimeoutOnResponsePacket
                    | ReceiveTimeoutServerUnresponsive
                    | EmptyTopicNameWithAliasesDisabled
                    | Disconnected(_)
                    | ClientState(NotConnected | ReceiveWhenNotConnectedOrConnecting) => {
                        memlog.warn(format!("mqtt: client error, reconnecting: {error}"));
                        continue 'connect;
                    }

                    ClientState(
                        AuthNotSupported
                        | ReceivedQos2PublishNotSupported
                        | UnexpectedPuback
                        | UnexpectedPubackPacketIdentifier
                        | UnexpectedSuback
                        | UnexpectedSubackPacketIdentifier
                        | UnexpectedUnsuback
                        | UnexpectedUnsubackPacketIdentifier
                        | UnexpectedPingresp
                        | ServerOnlyMessageReceived
                        | ReceivedConnackWhenNotConnecting,
                    ) => {
                        memlog.warn(format!("mqtt: protocol-fatal error, reconnecting: {error}"));
                        continue 'connect;
                    }

                    noncrit_error => {
                        memlog.info(format!("mqtt: client error: {noncrit_error}"));
                        continue 'main;
                    }
                }
            }
        } // 'main loop
    } // 'connect loop
}

//
// MQTT handling of incoming messages.
//

struct MqttHandler<'h> {
    topics: &'h TopicTable,
    shared_flash: &'static SharedFlashMutex<FlashStorage<'static>>,
    config_sender: ConfigSender<'h>,
    ssrcontrol_duty_sender: SsrDutyDynSender,
    heater_state: SharedState,
    otalisten_signal: &'static OtaListenSignal,
    memlog: SharedLogger,
}

impl<'h, const P: usize> EventHandler<P> for MqttHandler<'h> {
    // EventHandler::handle_event` errors are treated as client errors, not
    // normal packet-level outcomes.
    //
    // `EventHandlerError`s “propagate to the user of the client, and so are
    // likely to cause the client to be disconnected”. Log or use another error
    // path if you do not want that behavior.
    async fn handle_event(
        &mut self,
        event: ClientReceivedEvent<'_, P>,
    ) -> Result<(), EventHandlerError> {
        let ClientReceivedEvent::ApplicationMessage(message) = event else {
            return Ok(());
        };

        match message.topic_name {
            //
            // Receive duty updates on devices/heater/<id>/duty/set
            topic if topic == &self.topics[Topic::DutySet] => {
                let duty_str = core::str::from_utf8(message.payload)?;

                let duty: u8 = duty_str
                    .parse()
                    .map_err(|_| EventHandlerError::InvalidApplicationMessage)?;

                if !((0..=100).contains(&duty)) {
                    return Err(EventHandlerError::UnexpectedApplicationMessage);
                }

                // Duty setters must identify themselves with a "device:<device_id>" property.
                let sender_prop = find_user_property(&message.properties, "device", None)
                    .map(|property| property.value());

                let Some(sender_id) = sender_prop.filter(|id| !id.trim().is_empty()) else {
                    return Err(EventHandlerError::InvalidApplicationMessage);
                };

                // Duty setters must announce the type of control they are requesting
                // ('remote' or 'manual') with a "control:<type>" property.
                let control_type = find_user_property(&message.properties, "control", None)
                    .map(|property| property.value());

                match control_type {
                    // The duty sender is exerting manual control.
                    Some("manual") => {
                        self.heater_state
                            .lock()
                            .await
                            .transition_to_manual(sender_id, duty);

                        self.ssrcontrol_duty_sender.send(duty);
                        Ok(())
                    }

                    // The duty sender is a remote.
                    Some("remote") => {
                        let state_result = self
                            .heater_state
                            .lock()
                            .await
                            .remote_update_duty(sender_id, duty);

                        // Remotes can lose control, returning an error.
                        if state_result.is_err() {
                            Err(EventHandlerError::UnexpectedApplicationMessage)
                        } else {
                            self.ssrcontrol_duty_sender.send(duty);
                            Ok(())
                        }
                    }

                    Some(_) => Err(EventHandlerError::UnexpectedApplicationMessage),
                    None => Err(EventHandlerError::InvalidApplicationMessage),
                }
            }

            //
            // Open an OTA window when messaged on devices/heater/<id>/ota/open
            topic if topic == &self.topics[Topic::OtaOpen] => {
                self.otalisten_signal.signal(super::ota::OtaListen::Open);
                Ok(())
            }

            //
            // Reset when messaged on devices/heater/<id>/reset
            topic if topic == &self.topics[Topic::Reset] => {
                if !message.retain {
                    esp_hal::system::software_reset();
                }
                Ok(())
            }

            //
            // Receive configuration fetch requests on devices/heater/<id>/config/get
            topic if topic == &self.topics[Topic::ConfigGet] => {
                // Note: we deliberately ignore a number of errors. The user confirmation of success is
                // getting the new config echoed back in the `Config` topic.

                // Instance a kvstore.
                let mut ptable_buffer = [0u8; PARTITION_TABLE_MAX_LEN];
                let mut kv_flash = SharedFlash::new(self.shared_flash);
                let Ok(mut kvstore) = KeyValueStore::new(&mut kv_flash, &mut ptable_buffer) else {
                    self.memlog.warn("mqtt: failed to open kvstore");
                    return Ok(());
                };

                // Retrieve the item and send the new config back.
                let mut kv_buffer = alloc::vec![0u8; CONFIG_BUFFER_SIZE];
                if let Ok(Some(config)) = kvstore.fetch_item::<String>(&mut kv_buffer, &0).await {
                    self.config_sender.try_send(config.into_bytes()).ok();
                }

                Ok(())
            }

            //
            // Receive configuration replacement requests on devices/heater/<id>/config/set
            topic if topic == &self.topics[Topic::ConfigSet] => {
                // Note: we deliberately ignore a number of errors. The user confirmation of success is
                // getting the new config echoed back in the `Config` topic.

                // See if the new config will deserialize.
                let validate_config = ron::Options::default()
                    .with_default_extension(ron::extensions::Extensions::IMPLICIT_SOME)
                    .from_bytes::<KvConfig>(message.payload);
                if let Err(error) = validate_config {
                    self.memlog.warn(format!("mqtt: invalid config: {error}"));
                    return Ok(());
                }

                // Instance a kvstore.
                let mut ptable_buffer = [0u8; PARTITION_TABLE_MAX_LEN];
                let mut kv_flash = SharedFlash::new(self.shared_flash);
                let Ok(mut kvstore) = KeyValueStore::new(&mut kv_flash, &mut ptable_buffer) else {
                    self.memlog.warn("mqtt: failed to open kvstore");
                    return Ok(());
                };

                // Store the item and send the new config back.
                let mut kv_buffer = alloc::vec![0u8; CONFIG_BUFFER_SIZE];
                let payload = Vec::from(message.payload);
                let result = kvstore.store_item(&mut kv_buffer, &0, &payload).await;
                if result.is_ok() {
                    self.config_sender.try_send(payload).ok();
                }

                Ok(())
            }

            //
            //
            unrecognized_topic => {
                self.memlog
                    .warn(format!("unexpected topic: {}", unrecognized_topic));
                // Note: we deliberately do not error on an unexpected topic.
                Ok(())
            }
        }
    }
}

#[allow(dead_code)]
fn find_user_property<'p, const N: usize>(
    properties: &heapless::Vec<PublishProperty<'p>, N>,
    name: &str,
    value: Option<&str>,
) -> Option<StringPair<'p>> {
    properties.iter().find_map(|property| {
        let PublishProperty::UserProperty(user_property) = property else {
            return None;
        };

        if user_property.value().name() != name {
            return None;
        }

        if let Some(value) = value
            && value != user_property.value().value()
        {
            return None;
        }

        Some(user_property.value())
    })
}
