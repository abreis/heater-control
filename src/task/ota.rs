use crate::{
    memlog::SharedLogger,
    shared_flash::{SharedFlash, SharedFlashMutex},
    task::net_monitor::NetStatusDynReceiver,
};
use alloc::{boxed::Box, format, string::ToString};
use embassy_futures::select::{Either, select};
use embassy_net::{Stack, tcp::TcpSocket};
use embassy_sync::{blocking_mutex::raw::NoopRawMutex, signal};
use embassy_time::{Duration, Timer};
use embedded_storage::Storage;
use esp_bootloader_esp_idf::{
    ota::OtaImageState,
    ota_updater::OtaUpdater,
    partitions::{FlashRegion, PARTITION_TABLE_MAX_LEN, PartitionType, read_partition_table},
};
use esp_hal::{
    peripherals,
    sha::{self, ShaDigest},
};
use esp_storage::FlashStorage;
use postcard::{
    accumulator::{CobsAccumulator, FeedResult},
    to_slice_cobs,
};
use serde::{Deserialize, Serialize};

const OTA_PROTOCOL_VERSION: u8 = 1;
const OTA_PORT: u16 = 3232;
const MAX_CHUNK_LEN: usize = 4096;
const SERVER_FRAME_BUFFER_LEN: usize = 64;
// Client chunk frames need room for postcard enum/length overhead and COBS expansion.
const CLIENT_FRAME_BUFFER_LEN: usize = MAX_CHUNK_LEN + 128;
const LISTEN_WINDOW: Duration = Duration::from_secs(60);
const UPLOAD_STALL_TIMEOUT: Duration = Duration::from_secs(15);
const SOCKET_BUFFER_LEN: usize = 2048;
const SHA256_LEN: usize = 32;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OtaListen {
    Open,
}

pub type OtaListenSignal = signal::Signal<NoopRawMutex, OtaListen>;

pub fn init() -> &'static OtaListenSignal {
    Box::leak(Box::new(OtaListenSignal::new()))
}

#[allow(clippy::large_enum_variant)]
#[derive(Serialize, Deserialize)]
enum ClientFrame {
    Begin {
        image_size: u32,
        sha256: [u8; SHA256_LEN],
    },
    Chunk {
        data: heapless::Vec<u8, MAX_CHUNK_LEN>,
    },
    Finish,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
enum ServerFrame {
    Hello {
        protocol_version: u8,
        max_chunk_size: u16,
    },
    BeginAck,
    FinishAck,
    Error(OtaError),
}

impl ServerFrame {
    async fn write(self, socket: &mut TcpSocket<'_>) -> Result<(), OtaError> {
        let mut buffer = [0u8; SERVER_FRAME_BUFFER_LEN];
        let encoded = to_slice_cobs(&self, &mut buffer).map_err(|_| OtaError::Internal)?;

        let mut written = 0;
        while written < encoded.len() {
            match socket.write(&encoded[written..]).await {
                Ok(0) | Err(_) => return Err(OtaError::Connection),
                Ok(count) => written += count,
            }
        }

        socket.flush().await.map_err(|_| OtaError::Connection)
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
enum OtaError {
    // Note: don't try to push this variant to clients.
    Connection,
    Protocol,
    SizeMismatch,
    ChecksumMismatch,
    Timeout,
    Internal,
}
impl From<esp_bootloader_esp_idf::partitions::Error> for OtaError {
    fn from(_error: esp_bootloader_esp_idf::partitions::Error) -> Self {
        OtaError::Internal
    }
}

#[embassy_executor::task]
pub async fn run(
    stack: Stack<'static>,
    shared_flash: &'static SharedFlashMutex<FlashStorage<'static>>,
    peripheral_sha: peripherals::SHA<'static>,
    listen_signal: &'static OtaListenSignal,
    mut netstatus_receiver: NetStatusDynReceiver,
    memlog: SharedLogger,
) {
    let mut sha = sha::Sha::new(peripheral_sha);

    listen_signal.signal(OtaListen::Open);

    loop {
        // Wait for an activation signal.
        listen_signal.wait().await;

        // Wait for the network to be up and configured.
        netstatus_receiver
            .get_and(|status| status.link_up && status.ip_config.is_some())
            .await;

        let mut rx_buffer = [0u8; SOCKET_BUFFER_LEN];
        let mut tx_buffer = [0u8; SOCKET_BUFFER_LEN];
        let mut socket = TcpSocket::new(stack, &mut rx_buffer, &mut tx_buffer);
        socket.set_keep_alive(Some(Duration::from_secs(5)));

        // Set a deadline to close the listening window.
        let deadline_fut = Timer::after(LISTEN_WINDOW);
        let accept_fut = socket.accept(OTA_PORT);

        memlog.info("ota: opening listen window");

        match select(deadline_fut, accept_fut).await {
            // OTA window closed
            Either::First(_timeout) => {
                memlog.info("ota: listen window expired");
            }

            // Connection received.
            Either::Second(accept) => match accept {
                Err(_error) => {
                    // Open another listening window following an error.
                    listen_signal.signal(OtaListen::Open);
                }

                //
                // Connection accepted, proceed with OTA update.
                Ok(()) => {
                    let endpoint = socket
                        .remote_endpoint()
                        .map(|e| e.addr.to_string())
                        .unwrap_or("noaddr".to_string());
                    memlog.info(format!("ota: client connected: {endpoint}"));

                    let result = handle_session(&mut socket, &mut sha, shared_flash).await;

                    if let Err(error) = result {
                        memlog.warn(format!("ota: update failed: {error:?}"));
                        // Open another listening window following an error.
                        listen_signal.signal(OtaListen::Open);
                    } else {
                        memlog.info("ota: update complete: new image flashed");
                    }
                }
            },
        }

        // Clean up before looping.
        // Always runs regardless of outcome.
        socket.abort();
        socket.flush().await.ok();
    }
}

async fn handle_session(
    socket: &mut TcpSocket<'_>,
    sha: &mut sha::Sha<'static>,
    shared_flash: &'static SharedFlashMutex<FlashStorage<'static>>,
) -> Result<(), OtaError> {
    let mut ota_flash = SharedFlash::new(shared_flash);
    let mut ptable_buffer = [0; PARTITION_TABLE_MAX_LEN];

    // Catch any errors so we can send them back to the user.
    let catch: Result<(), OtaError> = async {
        // Send the user a hello frame.
        let hello_frame = ServerFrame::Hello {
            protocol_version: OTA_PROTOCOL_VERSION,
            max_chunk_size: MAX_CHUNK_LEN as u16,
        };
        hello_frame.write(socket).await?;

        let mut frame_reader = FrameReader::new();
        let mut update: Option<OngoingUpdate<'_, '_>> = None;

        loop {
            let frame = frame_reader.read_frame(socket).await?;

            match frame {
                // Opening frame.
                ClientFrame::Begin { image_size, sha256 } => {
                    if update.is_some() || image_size == 0 {
                        return Err(OtaError::Protocol);
                    }

                    // Resolve the next OTA slot first, then cache a writable flash region for it.
                    let mut otaupdater = OtaUpdater::new(&mut ota_flash, &mut ptable_buffer)?;
                    let (_target_partition, part_type) = otaupdater.next_partition()?;

                    // Note: this is a roundabout way to get a FlashRegion that's not tied to the OtaUpdater.
                    let ota_ptable = read_partition_table(&mut ota_flash, &mut ptable_buffer)?;
                    let target_partition = ota_ptable
                        .find_partition(PartitionType::App(part_type))?
                        .ok_or(OtaError::Internal)?
                        .as_embedded_storage(&mut ota_flash);

                    if image_size as usize > target_partition.partition_size() {
                        return Err(OtaError::SizeMismatch);
                    }

                    update = Some(OngoingUpdate {
                        expected_len: image_size,
                        written_len: 0,
                        expected_sha256: sha256,
                        digest: sha.start::<sha::Sha256>(),
                        target_partition,
                    });

                    ServerFrame::BeginAck.write(socket).await?;
                }

                // Frames with chunks of the image.
                ClientFrame::Chunk { data } => {
                    let update = update.as_mut().ok_or(OtaError::Protocol)?;
                    update.write_chunk(&data)?;
                }

                // Finishing frame.
                ClientFrame::Finish => {
                    let update = update.take().ok_or(OtaError::Protocol)?;
                    update.finish_update()?;

                    let mut otaupdater = OtaUpdater::new(&mut ota_flash, &mut ptable_buffer)?;
                    otaupdater.activate_next_partition()?;
                    otaupdater.set_current_ota_state(OtaImageState::New)?;

                    ServerFrame::FinishAck.write(socket).await?;

                    return Ok(());
                }
            }
        }
    }
    .await;

    //
    // If we got any errors, try to write an error message back to the user.
    if let Err(error) = catch
        && error != OtaError::Connection
    {
        ServerFrame::Error(error).write(socket).await.ok();
    }
    catch
}

//
// Update progress tracker.
//

struct OngoingUpdate<'sha, 'ota> {
    expected_len: u32,
    written_len: u32,
    expected_sha256: [u8; SHA256_LEN],
    digest: ShaDigest<'static, sha::Sha256, &'sha mut sha::Sha<'static>>,
    target_partition: FlashRegion<'ota, SharedFlash<'static, FlashStorage<'static>>>,
}

impl<'sha, 'ota> OngoingUpdate<'sha, 'ota> {
    fn write_chunk(&mut self, chunk: &[u8]) -> Result<(), OtaError> {
        let remaining_len = (self.expected_len - self.written_len) as usize;
        let cond1 = chunk.is_empty();
        let cond2 = chunk.len() > remaining_len;
        let cond3 = chunk.len() != remaining_len && chunk.len() != MAX_CHUNK_LEN;
        if cond1 || cond2 || cond3 {
            return Err(OtaError::SizeMismatch);
        }

        self.target_partition.write(self.written_len, chunk)?;
        self.written_len += chunk.len() as u32;

        // Feed the new chunk into the hasher.
        let mut remaining = chunk;
        while !remaining.is_empty() {
            remaining = nb::block!(self.digest.update(remaining)).unwrap();
        }

        Ok(())
    }

    fn finish_update(mut self) -> Result<(), OtaError> {
        if self.written_len != self.expected_len {
            return Err(OtaError::SizeMismatch);
        }

        let mut final_digest = [0u8; SHA256_LEN];
        nb::block!(self.digest.finish(&mut final_digest)).unwrap();
        if final_digest != self.expected_sha256 {
            return Err(OtaError::ChecksumMismatch);
        }

        Ok(())
    }
}

//
// Frame reconstruction.
//

struct FrameReader {
    accumulator: CobsAccumulator<CLIENT_FRAME_BUFFER_LEN>,
    pending: [u8; SOCKET_BUFFER_LEN],
    pending_len: usize,
    has_partial_frame: bool,
}

impl FrameReader {
    fn new() -> Self {
        Self {
            accumulator: CobsAccumulator::new(),
            pending: [0; SOCKET_BUFFER_LEN],
            pending_len: 0,
            has_partial_frame: false,
        }
    }

    async fn read_frame(&mut self, socket: &mut TcpSocket<'_>) -> Result<ClientFrame, OtaError> {
        loop {
            if self.pending_len != 0
                && let Some(frame) = self.feed_pending()?
            {
                return Ok(frame);
            }

            let read_fut = socket.read(&mut self.pending);
            let timeout_fut = Timer::after(UPLOAD_STALL_TIMEOUT);
            match select(read_fut, timeout_fut).await {
                //
                Either::First(socket_read) => match socket_read {
                    Ok(0) => {
                        if self.has_partial_frame {
                            Err(OtaError::Protocol)
                        } else {
                            Err(OtaError::Connection)
                        }?
                    }

                    Ok(count) => self.pending_len = count,

                    Err(_error) => Err(OtaError::Connection)?,
                },

                //
                Either::Second(_timeout) => Err(OtaError::Timeout)?,
            }
        }
    }

    fn feed_pending(&mut self) -> Result<Option<ClientFrame>, OtaError> {
        let input_len = self.pending_len;
        match self
            .accumulator
            .feed::<ClientFrame>(&self.pending[..input_len])
        {
            FeedResult::Success { data, remaining } => {
                self.retain_remaining(input_len, remaining.len());
                self.has_partial_frame = false;
                Ok(Some(data))
            }
            FeedResult::Consumed => {
                self.pending_len = 0;
                self.has_partial_frame = true;
                Ok(None)
            }

            FeedResult::OverFull(remaining) => {
                self.retain_remaining(input_len, remaining.len());
                self.has_partial_frame = false;
                Err(OtaError::Protocol)
            }
            FeedResult::DeserError(remaining) => {
                self.retain_remaining(input_len, remaining.len());
                self.has_partial_frame = false;
                Err(OtaError::Protocol)
            }
        }
    }

    fn retain_remaining(&mut self, input_len: usize, remaining_len: usize) {
        if remaining_len == 0 {
            self.pending_len = 0;
            return;
        }

        let remaining_start = input_len - remaining_len;
        self.pending.copy_within(remaining_start..input_len, 0);
        self.pending_len = remaining_len;
    }
}
