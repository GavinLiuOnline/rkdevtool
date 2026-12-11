use std::fs::{self, File};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::builder::styling::{AnsiColor, Styles};
use clap::builder::StyledStr;
use clap::{ArgGroup, Parser, Subcommand, ValueEnum};
use rkdevtool_native::{
    hash_file, DeviceDescriptor, DeviceQuery, ImageRow, Library, NativeError, NativeService,
    OperationRequest, TaskEvent, TaskSnapshot, TaskState, IMAGE_KIND, LOADER_KIND,
};
use serde::Deserialize;
use serde_json::{json, Value};

#[path = "adb.rs"]
mod adb;

const HELP_STYLES: Styles = Styles::styled()
    .header(AnsiColor::BrightGreen.on_default().bold())
    .usage(AnsiColor::BrightGreen.on_default().bold())
    .literal(AnsiColor::BrightCyan.on_default().bold())
    .placeholder(AnsiColor::Cyan.on_default());

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Progress {
    Auto,
    Plain,
    Jsonl,
    Off,
}

#[derive(Debug, Parser)]
#[command(name = "rkdevtool-cli", version, styles = HELP_STYLES, help_template = command_help_template(),
    about = "Rockchip flashing and Android device tools")]
struct Cli {
    /// Exact ID from list-devices or adb devices; required with multiple boards.
    #[arg(long, global = true, value_name = "ID")]
    device: Option<String>,
    /// Native service cache directory; firmware data is streamed from the input.
    #[arg(long, global = true, value_name = "PATH")]
    cache_dir: Option<PathBuf>,
    /// Collected Loader and image library; defaults to the user data directory.
    #[arg(long, global = true, value_name = "PATH")]
    library_dir: Option<PathBuf>,
    /// Write a single structured final result to stdout.
    #[arg(long, global = true)]
    json: bool,
    /// Progress goes to stderr. JSONL is intended for automation.
    #[arg(long, global = true, value_enum, default_value = "auto",
        num_args = 0..=1, default_missing_value = "plain", require_equals = true)]
    progress: Progress,
    /// Inspect the operation without downloading a Loader, writing files or changing the device.
    #[arg(long, global = true)]
    dry_run: bool,
    /// Explicitly authorize erase operations and serial-number clearing.
    #[arg(long, global = true)]
    yes: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Work with Android Debug Bridge devices over USB.
    #[command(visible_alias = "ad", help_template = adb::help_template())]
    Adb {
        #[command(subcommand)]
        command: adb::AdbCommand,
    },
    /// List RockUSB devices and their location IDs.
    #[command(visible_aliases = ["ld", "devices"])]
    ListDevices,
    /// Read chip, flash, storage and capability information.
    #[command(visible_alias = "i")]
    Info,
    /// Read the current storage's GPT or parameter partition table.
    #[command(visible_alias = "ppt")]
    PartitionList,
    /// Read chip information.
    #[command(visible_alias = "rci")]
    ChipInfo,
    /// Read the flash identifier.
    #[command(visible_alias = "rid")]
    FlashId,
    /// Read flash geometry.
    #[command(visible_alias = "rfi")]
    FlashInfo,
    /// Read device capabilities.
    #[command(visible_alias = "rcb")]
    Capability,
    /// Read secure boot mode on a supported Maskrom device.
    #[command(visible_alias = "rsm")]
    SecureMode,
    /// Test device readiness.
    #[command(visible_alias = "td")]
    TestDevice,
    /// Show the active storage medium.
    #[command(visible_alias = "st")]
    Storage,
    /// Switch storage by name or the GUI's 1-based index.
    #[command(visible_alias = "ss")]
    SwitchStorage { storage: String },
    /// Download the board's matching Loader into RAM.
    #[command(visible_alias = "db")]
    DownloadBoot { path: PathBuf },
    /// Write an image to exactly one named partition or explicit sector address.
    #[command(visible_alias = "wl", group(ArgGroup::new("target").required(true).args(["partition", "address"])))]
    WriteImage {
        path: PathBuf,
        #[arg(long)]
        partition: Option<String>,
        #[arg(long, value_parser = parse_sector)]
        address: Option<u64>,
        #[arg(long)]
        storage: Option<String>,
        #[arg(long)]
        no_reboot: bool,
        #[arg(long)]
        verify: bool,
    },
    /// Upgrade a complete RKFW/RKAF firmware package.
    #[command(visible_alias = "uf")]
    Upgrade {
        path: PathBuf,
        #[arg(long)]
        no_reboot: bool,
        #[arg(long)]
        verify: bool,
    },
    /// Write enabled Download Image rows from a JSON configuration.
    #[command(visible_alias = "di")]
    DownloadImage {
        #[arg(long, value_name = "JSON")]
        config: PathBuf,
        #[arg(long)]
        no_reboot: bool,
        #[arg(long)]
        verify: bool,
    },
    /// Collect Loader files on this host and reuse them by name.
    #[command(visible_alias = "lr")]
    Loader {
        #[command(subcommand)]
        command: LibraryCommand,
    },
    /// Collect disk images on this host and reuse them by name.
    #[command(visible_alias = "img")]
    Image {
        #[command(subcommand)]
        command: LibraryCommand,
    },
    /// Back up the whole selected storage into a local image file.
    #[command(visible_alias = "bk")]
    Backup {
        /// Destination file; defaults to <library>/backups/<chip>-<stamp>.img.
        path: Option<PathBuf>,
    },
    /// Erase a sector range (512-byte sectors); requires --yes.
    #[command(visible_alias = "el")]
    EraseSectors {
        #[arg(value_parser = parse_sector)]
        start: u64,
        #[arg(value_parser = parse_count)]
        count: u64,
    },
    /// Erase the entire selected flash; requires --yes.
    #[command(visible_alias = "ef")]
    EraseFlash,
    /// Erase a named partition; requires --yes.
    #[command(visible_alias = "e")]
    Erase {
        #[arg(long)]
        partition: String,
    },
    /// Export flash sectors to a local file.
    #[command(visible_alias = "rl")]
    ExportImage {
        path: PathBuf,
        #[arg(long, default_value = "0", value_parser = parse_sector)]
        start: u64,
        #[arg(long, value_parser = parse_count)]
        count: Option<u64>,
    },
    /// Clear the device's stored serial number; requires --yes.
    #[command(visible_alias = "cs")]
    ClearSerial,
    /// Export the device's serial console log to a new local file.
    #[command(visible_alias = "rcl")]
    ExportSerialLog { path: PathBuf },
    /// Request USB3 operation on a supported RockUSB device.
    #[command(visible_alias = "su3")]
    SwitchUsb3,
    /// Reboot the device after any pending write has completed.
    #[command(visible_alias = "rd")]
    Reboot,
    /// Reboot the device into Maskrom mode.
    #[command(visible_aliases = ["mr", "enter-maskrom"])]
    Maskrom,
    /// Inspect a local firmware package without accessing USB.
    #[command(visible_alias = "fi")]
    FirmwareInfo { path: PathBuf },
    /// Extract a local firmware package without accessing USB.
    #[command(visible_alias = "xf")]
    ExtractFirmware { path: PathBuf, output: PathBuf },
}

/// Import, list and delete entries of one collected kind.
#[derive(Debug, Subcommand)]
enum LibraryCommand {
    /// Import a file, hashing it and storing a copy in the collection.
    Add {
        path: PathBuf,
        /// Stored name; defaults to the file name.
        #[arg(long)]
        name: Option<String>,
        /// Board or SoC the entry is known to work with.
        #[arg(long)]
        board: Option<String>,
        /// Firmware or image version label.
        #[arg(long)]
        version: Option<String>,
        /// Replace an existing entry with the same name.
        #[arg(long)]
        force: bool,
    },
    /// List collected entries with their hashes and availability.
    #[command(visible_alias = "ls")]
    List,
    /// Delete an entry and its stored file.
    Rm { name: String },
}

/// Keep aliases beside command names while leaving clap's parser and usages canonical.
fn command_help_template() -> StyledStr {
    subcommand_help_template(Command::augment_subcommands(clap::Command::new(
        "rkdevtool-cli",
    )))
}

fn subcommand_help_template(mut command: clap::Command) -> StyledStr {
    use std::fmt::Write as _;

    command.build();
    let rows: Vec<_> = command
        .get_subcommands()
        .filter(|subcommand| !subcommand.is_hide_set())
        .map(|subcommand| {
            let aliases = subcommand.get_visible_aliases().collect::<Vec<_>>();
            let label = if aliases.is_empty() {
                subcommand.get_name().to_owned()
            } else {
                format!("{} ({})", subcommand.get_name(), aliases.join(", "))
            };
            (label, subcommand.get_about().cloned().unwrap_or_default())
        })
        .collect();
    let width = rows.iter().map(|(label, _)| label.len()).max().unwrap_or(0);
    let literal = HELP_STYLES.get_literal();
    let header = HELP_STYLES.get_header();
    let mut template =
        StyledStr::from("{before-help}{about-with-newline}\n{usage-heading} {usage}\n\n");
    let _ = writeln!(template, "{header}Commands:{header:#}");
    for (label, about) in rows {
        let _ = writeln!(template, "  {literal}{label:<width$}{literal:#}  {about}");
    }
    let _ = write!(
        template,
        "\n{header}Options:{header:#}\n{{options}}{{after-help}}"
    );
    template
}

impl Command {
    fn name(&self) -> &'static str {
        match self {
            Self::Adb { command } => command.name(),
            Self::ListDevices => "list-devices",
            Self::Info => "info",
            Self::PartitionList => "partition-list",
            Self::ChipInfo => "chip-info",
            Self::FlashId => "flash-id",
            Self::FlashInfo => "flash-info",
            Self::Capability => "capability",
            Self::SecureMode => "secure-mode",
            Self::TestDevice => "test-device",
            Self::Storage => "storage",
            Self::SwitchStorage { .. } => "switch-storage",
            Self::DownloadBoot { .. } => "download-boot",
            Self::WriteImage { .. } => "write-image",
            Self::Upgrade { .. } => "upgrade",
            Self::DownloadImage { .. } => "download-image",
            Self::Loader { .. } => "loader",
            Self::Image { .. } => "image",
            Self::Backup { .. } => "backup",
            Self::EraseSectors { .. } => "erase-sectors",
            Self::EraseFlash => "erase-flash",
            Self::Erase { .. } => "erase",
            Self::ExportImage { .. } => "export-image",
            Self::ClearSerial => "clear-serial",
            Self::ExportSerialLog { .. } => "export-serial-log",
            Self::SwitchUsb3 => "switch-usb3",
            Self::Reboot => "reboot",
            Self::Maskrom => "maskrom",
            Self::FirmwareInfo { .. } => "firmware-info",
            Self::ExtractFirmware { .. } => "extract-firmware",
        }
    }
    fn erases(&self) -> bool {
        matches!(
            self,
            Self::EraseSectors { .. } | Self::EraseFlash | Self::Erase { .. }
        )
    }
}

fn parse_sector(value: &str) -> Result<u64, String> {
    let (digits, radix) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .map_or((value, 10), |digits| (digits, 16));
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return Err("expected unsigned sectors in decimal or 0x hexadecimal".into());
    }
    u64::from_str_radix(digits, radix).map_err(|_| "sector value exceeds u64".into())
}
fn parse_count(value: &str) -> Result<u64, String> {
    let count = parse_sector(value)?;
    if count == 0 {
        Err("sector count must be greater than zero".into())
    } else {
        Ok(count)
    }
}
fn parse_row_address(value: &str) -> Result<u64, NativeError> {
    let value = value.trim();
    let digits = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .unwrap_or(value);
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(NativeError::invalid(
            "Download configuration addresses use hexadecimal sectors",
        ));
    }
    u64::from_str_radix(digits, 16).map_err(|_| NativeError::invalid("Sector address exceeds u64"))
}
fn input_file(path: &Path) -> Result<(), NativeError> {
    let metadata = fs::metadata(path)
        .map_err(|e| NativeError::invalid(format!("Cannot read {}: {e}", path.display())))?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err(NativeError::invalid(format!(
            "Input must be a nonempty regular file: {}",
            path.display()
        )));
    }
    File::open(path)?;
    Ok(())
}

/// Collected entries live in the user data directory so clearing caches never
/// deletes a Loader or a disk image.
fn library_root(cli: &Cli) -> PathBuf {
    if let Some(directory) = &cli.library_dir {
        return directory.clone();
    }
    if let Some(directory) = dirs::data_dir() {
        return directory.join("rkdevtool").join("library");
    }
    cli.cache_dir
        .clone()
        .or_else(|| dirs::cache_dir().map(|path| path.join("rkdevtool")))
        .unwrap_or_else(|| PathBuf::from(".rkdevtool"))
        .join("library")
}

/// A bare name that is not a file on disk selects a collected entry, so
/// `db rk3399_loader.bin` and `wl p710.img` work from any directory.
fn resolve_input(cli: &Cli, path: &Path, kinds: &[&str]) -> Result<PathBuf, NativeError> {
    if path.exists() {
        return Ok(path.to_path_buf());
    }
    let Some(reference) = path.to_str() else {
        return Ok(path.to_path_buf());
    };
    if reference.is_empty() || reference.contains(['/', '\\']) {
        return Ok(path.to_path_buf());
    }
    Ok(Library::new(library_root(cli))
        .resolve(kinds, reference)?
        .unwrap_or_else(|| path.to_path_buf()))
}

fn stamp() -> String {
    chrono::Local::now().format("%Y%m%d-%H%M%S").to_string()
}

/// Keep backup file names readable: ASCII chip bytes when present, else hex.
fn chip_name(info: &Value) -> String {
    let bytes: Vec<u8> = info
        .get("chip")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_u64)
                .map(|byte| byte as u8)
                .collect()
        })
        .unwrap_or_default();
    let text: String = bytes
        .iter()
        .filter(|byte| byte.is_ascii_graphic())
        .map(|byte| *byte as char)
        .collect();
    let raw: String = if text.is_empty() {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    } else {
        text
    };
    let cleaned: String = raw
        .chars()
        .filter(|value| value.is_ascii_alphanumeric() || *value == '-' || *value == '_')
        .collect();
    if cleaned.is_empty() {
        "device".into()
    } else {
        cleaned
    }
}

#[derive(Debug, Deserialize)]
struct DownloadConfig {
    rows: Vec<ImageRow>,
    #[serde(default)]
    force_by_address: bool,
}

fn preflight(cli: &Cli) -> Result<Option<DownloadConfig>, NativeError> {
    if cli.command.erases() && !cli.yes && !cli.dry_run {
        return Err(NativeError::new(
            "confirmation_required",
            "Erase requires explicit --yes (or --dry-run for inspection)",
        ));
    }
    if matches!(cli.command, Command::ClearSerial) && !cli.yes && !cli.dry_run {
        return Err(NativeError::new(
            "confirmation_required",
            "Clearing the serial number requires explicit --yes (or --dry-run for inspection)",
        ));
    }
    match &cli.command {
        Command::DownloadBoot { path } => input_file(&resolve_input(cli, path, &[LOADER_KIND])?)?,
        Command::WriteImage { path, .. } | Command::Upgrade { path, .. } => {
            input_file(&resolve_input(cli, path, &[IMAGE_KIND])?)?
        }
        Command::FirmwareInfo { path } | Command::ExtractFirmware { path, .. } => input_file(path)?,
        Command::DownloadImage { config, .. } => {
            input_file(config)?;
            let mut parsed: DownloadConfig =
                serde_json::from_slice(&fs::read(config)?).map_err(|e| {
                    NativeError::invalid(format!("Invalid download configuration: {e}"))
                })?;
            // Keep configurations relocatable: relative image paths belong to
            // the JSON file's directory rather than the caller's working dir.
            let parent = config.parent().unwrap_or_else(|| Path::new("."));
            for row in &mut parsed.rows {
                row.path = resolve_input(cli, &row.path, &[IMAGE_KIND])?;
                if row.path.is_relative() {
                    row.path = parent.join(&row.path);
                }
            }
            let enabled: Vec<_> = parsed.rows.iter().filter(|r| r.enabled).collect();
            if enabled.is_empty() {
                return Err(NativeError::invalid("Enable at least one image row"));
            }
            for row in enabled {
                input_file(&row.path)?;
                if row.name.trim().is_empty() {
                    return Err(NativeError::invalid("Image row name is empty"));
                }
                if parsed.force_by_address
                    && !row.name.eq_ignore_ascii_case("loader")
                    && !row.name.eq_ignore_ascii_case("bootloader")
                {
                    parse_row_address(&row.address)?;
                }
            }
            return Ok(Some(parsed));
        }
        Command::EraseSectors { start, count } => {
            start
                .checked_add(*count)
                .ok_or_else(|| NativeError::invalid("Sector range overflows"))?;
        }
        Command::ExportImage {
            start,
            count: Some(count),
            ..
        } => {
            start
                .checked_add(*count)
                .ok_or_else(|| NativeError::invalid("Sector range overflows"))?;
        }
        _ => {}
    }
    if let Command::ExportImage { path, .. } | Command::ExportSerialLog { path } = &cli.command {
        if path.is_dir() {
            return Err(NativeError::invalid("Export destination is a directory"));
        }
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            if !parent.is_dir() {
                return Err(NativeError::invalid(
                    "Export parent directory does not exist",
                ));
            }
        }
    }
    if let Command::WriteImage {
        partition: Some(name),
        ..
    } = &cli.command
    {
        if name.trim().is_empty() || name.eq_ignore_ascii_case("loader") {
            return Err(NativeError::invalid(
                "Use a partition name; Loader RAM downloads use download-boot",
            ));
        }
    }
    Ok(None)
}

fn select_device(
    requested: Option<&str>,
    devices: &[DeviceDescriptor],
) -> Result<String, NativeError> {
    if let Some(id) = requested {
        return devices
            .iter()
            .find(|d| d.id == id)
            .map(|d| d.id.clone())
            .ok_or_else(|| {
                NativeError::new("device_not_found", format!("Device {id} is not connected"))
            });
    }
    match devices {
        [] => Err(NativeError::new(
            "device_not_found",
            "No RockUSB device connected",
        )),
        [device] => Ok(device.id.clone()),
        _ => Err(NativeError::new(
            "device_ambiguous",
            "Multiple devices connected; use --device ID",
        )),
    }
}

fn request(
    cli: &Cli,
    device_id: String,
    config: Option<DownloadConfig>,
) -> Result<OperationRequest, NativeError> {
    let query = match cli.command {
        Command::Info => Some(DeviceQuery::Info),
        Command::PartitionList => Some(DeviceQuery::Partitions),
        Command::ChipInfo => Some(DeviceQuery::ChipInfo),
        Command::FlashId => Some(DeviceQuery::FlashId),
        Command::FlashInfo => Some(DeviceQuery::FlashInfo),
        Command::Capability => Some(DeviceQuery::Capability),
        Command::SecureMode => Some(DeviceQuery::SecureMode),
        Command::TestDevice => Some(DeviceQuery::Test),
        Command::Storage => Some(DeviceQuery::Storage),
        _ => None,
    };
    if let Some(query) = query {
        return Ok(OperationRequest::Query { device_id, query });
    }
    Ok(match &cli.command {
        Command::SwitchStorage { storage } => OperationRequest::SwitchStorage {
            device_id,
            storage: storage.clone(),
        },
        Command::DownloadBoot { path } => OperationRequest::DownloadLoader {
            device_id,
            path: resolve_input(cli, path, &[LOADER_KIND])?,
        },
        Command::WriteImage {
            path,
            partition,
            address,
            storage,
            no_reboot,
            verify,
        } => OperationRequest::WriteImage {
            device_id,
            path: resolve_input(cli, path, &[IMAGE_KIND])?,
            partition: partition.clone(),
            address: *address,
            storage: storage.clone(),
            no_reboot: *no_reboot,
            verify: *verify,
        },
        Command::Upgrade {
            path,
            no_reboot,
            verify,
        } => OperationRequest::Upgrade {
            device_id,
            path: resolve_input(cli, path, &[IMAGE_KIND])?,
            no_reboot: *no_reboot,
            verify: *verify,
        },
        Command::DownloadImage {
            no_reboot, verify, ..
        } => {
            let config =
                config.ok_or_else(|| NativeError::invalid("Missing download configuration"))?;
            OperationRequest::DownloadImages {
                device_id,
                rows: config.rows,
                force_by_address: config.force_by_address,
                no_reboot: *no_reboot,
                verify: *verify,
            }
        }
        Command::EraseSectors { start, count } => OperationRequest::Erase {
            device_id,
            partition: None,
            start: Some(*start),
            count: Some(*count),
            all: false,
        },
        Command::EraseFlash => OperationRequest::Erase {
            device_id,
            partition: None,
            start: None,
            count: None,
            all: true,
        },
        Command::Erase { partition } => OperationRequest::Erase {
            device_id,
            partition: Some(partition.clone()),
            start: None,
            count: None,
            all: false,
        },
        Command::ExportImage { path, start, count } => OperationRequest::Export {
            device_id,
            path: path.clone(),
            start: *start,
            count: *count,
        },
        Command::ClearSerial => OperationRequest::ClearSerial { device_id },
        Command::ExportSerialLog { path } => OperationRequest::ExportSerialLog {
            device_id,
            path: path.clone(),
        },
        Command::SwitchUsb3 => OperationRequest::SwitchUsb3 { device_id },
        Command::Reboot => OperationRequest::Reboot {
            device_id,
            maskrom: false,
        },
        Command::Maskrom => OperationRequest::Reboot {
            device_id,
            maskrom: true,
        },
        _ => return Err(NativeError::invalid("Command dispatch mismatch")),
    })
}

fn write_event(
    output: &mut impl Write,
    event: &TaskEvent,
    mode: Progress,
    interactive: bool,
) -> io::Result<()> {
    match mode {
        Progress::Off => {}
        Progress::Jsonl => {
            serde_json::to_writer(&mut *output, event)?;
            writeln!(output)?;
        }
        Progress::Auto | Progress::Plain => {
            if let Some(progress) = &event.progress {
                let bytes = matches!(
                    progress.stage.as_str(),
                    "download_loader"
                        | "hash_source"
                        | "check_source"
                        | "write_partition"
                        | "write_gpt"
                        | "write_idblock"
                        | "export"
                        | "serial_log"
                        | "clear_serial"
                );
                let quantity = if bytes {
                    progress
                        .total
                        .map(|t| format!("{}/{}", byte_size(progress.completed), byte_size(t)))
                        .unwrap_or_else(|| byte_size(progress.completed))
                } else {
                    progress
                        .total
                        .map(|t| format!("{}/{}", progress.completed, t))
                        .unwrap_or_else(|| progress.completed.to_string())
                };
                let text = format!(
                    "{}{}: {quantity}",
                    progress.stage,
                    progress
                        .partition
                        .as_deref()
                        .map(|p| format!(" ({p})"))
                        .unwrap_or_default()
                );
                if interactive {
                    write!(output, "\r\x1b[2K{text}")?;
                    output.flush()?;
                } else {
                    writeln!(output, "{text}")?;
                }
            } else if let Some(message) = &event.message {
                if interactive {
                    writeln!(output, "\r\x1b[2K{message}")?;
                } else {
                    writeln!(output, "{message}")?;
                }
            }
        }
    }
    Ok(())
}
fn byte_size(value: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut size = value as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{value} B")
    } else {
        format!("{size:.2} {}", UNITS[unit])
    }
}
fn render_event(event: &TaskEvent, mode: Progress, interactive: bool) {
    // A broken diagnostic stream must not abort a USB write. The final stdout
    // write still determines whether the caller received a usable result.
    let _ = write_event(&mut io::stderr().lock(), event, mode, interactive);
}

async fn execute(cli: &Cli) -> Result<Value, NativeError> {
    if let Command::Adb { command } = &cli.command {
        return adb::execute(cli, command).await;
    }
    let library = Library::new(library_root(cli));
    match &cli.command {
        Command::Loader { command } => {
            return library_command(cli, &library, LOADER_KIND, command).await
        }
        Command::Image { command } => {
            return library_command(cli, &library, IMAGE_KIND, command).await
        }
        _ => {}
    }
    let config = preflight(cli)?;
    let cache = cli
        .cache_dir
        .clone()
        .or_else(|| dirs::cache_dir().map(|p| p.join("rkdevtool")))
        .ok_or_else(|| NativeError::invalid("Cannot resolve cache directory; use --cache-dir"))?;
    let service = NativeService::new(cache);
    match &cli.command {
        Command::FirmwareInfo { path } => return service.inspect_firmware(path).await,
        Command::ExtractFirmware { path, output } if cli.dry_run => {
            let firmware = service.inspect_firmware(path).await?;
            return Ok(json!({"dry_run":true,"output_dir":output,"firmware":firmware}));
        }
        Command::ExtractFirmware { path, output } => {
            return service.extract_firmware(path, output).await
        }
        _ => {}
    }
    let devices = service.list_devices().await?;
    if matches!(cli.command, Command::ListDevices) {
        return serde_json::to_value(devices).map_err(|e| NativeError::invalid(e.to_string()));
    }
    let id = select_device(cli.device.as_deref(), &devices)?;
    if let Command::Backup { path } = &cli.command {
        return backup(cli, &library, &service, &id, path.as_deref()).await;
    }
    let request = request(cli, id, config)?;
    run_task(cli, &service, request).await
}

async fn library_command(
    cli: &Cli,
    library: &Library,
    kind: &str,
    command: &LibraryCommand,
) -> Result<Value, NativeError> {
    match command {
        LibraryCommand::Add {
            path,
            name,
            board,
            version,
            force,
        } => {
            if cli.dry_run {
                let (name, destination, replace) = library.plan_add(kind, path, name.as_deref())?;
                return Ok(json!({
                    "dry_run": true,
                    "kind": kind,
                    "name": name,
                    "source": path,
                    "path": destination,
                    "replace": replace,
                }));
            }
            let entry = library
                .add(
                    kind,
                    path,
                    name.as_deref(),
                    board.as_deref(),
                    version.as_deref(),
                    *force,
                )
                .await?;
            Ok(json!({"added": entry}))
        }
        LibraryCommand::List => {
            let entries: Vec<Value> = library
                .entries(&[kind])?
                .into_iter()
                .map(|entry| {
                    let present = entry.present();
                    let mut value = serde_json::to_value(&entry)
                        .map_err(|error| NativeError::invalid(error.to_string()))?;
                    value["present"] = json!(present);
                    Ok(value)
                })
                .collect::<Result<_, NativeError>>()?;
            Ok(json!({
                "kind": kind,
                "root": library.kind_dir(kind),
                "entries": entries,
            }))
        }
        LibraryCommand::Rm { name } => {
            if cli.dry_run {
                let entry = library.lookup(&[kind], name)?.ok_or_else(|| {
                    NativeError::new("not_found", format!("{kind} {name} is not collected"))
                })?;
                return Ok(json!({"dry_run": true, "remove": entry}));
            }
            let entry = library.remove(kind, name).await?;
            Ok(json!({"removed": entry}))
        }
    }
}

/// Full-storage backup with a metadata record next to the image, replacing the
/// manual `rkdeveloptool rl 0 <sectors>` dance.
async fn backup(
    cli: &Cli,
    library: &Library,
    service: &NativeService,
    device_id: &str,
    path: Option<&Path>,
) -> Result<Value, NativeError> {
    let info = service
        .run(OperationRequest::Query {
            device_id: device_id.into(),
            query: DeviceQuery::Info,
        })
        .await?;
    let chip = chip_name(&info);
    let storage = info["storage"]
        .as_str()
        .unwrap_or("storage")
        .to_ascii_lowercase();
    let name = format!("{chip}-{storage}-{}.img", stamp());
    let target = match path {
        Some(directory) if directory.is_dir() => directory.join(name),
        Some(path) => path.to_path_buf(),
        None => library.root().join("backups").join(name),
    };
    if target.is_dir() {
        return Err(NativeError::invalid("Backup destination is a directory"));
    }
    if let Some(parent) = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|error| {
            NativeError::new(
                "io",
                format!("Create backup directory {}: {error}", parent.display()),
            )
        })?;
    }
    let plan = json!({
        "path": target,
        "chip": info["chip"].clone(),
        "storage": info["storage"].clone(),
        "sectors": info["sectors"].clone(),
        "flash_id": info["flash_id"].clone(),
    });
    if cli.dry_run {
        return Ok(json!({"dry_run": true, "backup": plan}));
    }
    let exported = run_task(
        cli,
        service,
        OperationRequest::Export {
            device_id: device_id.into(),
            path: target.clone(),
            start: 0,
            count: None,
        },
    )
    .await?;
    let size = fs::metadata(&target)?.len();
    let sha256 = hash_file(&target).await?;
    Ok(json!({
        "path": target,
        "size_bytes": size,
        "sha256": sha256,
        "chip": info["chip"].clone(),
        "storage": info["storage"].clone(),
        "sectors": info["sectors"].clone(),
        "flash_id": info["flash_id"].clone(),
        "exported": exported,
    }))
}

async fn run_task(
    cli: &Cli,
    service: &NativeService,
    request: OperationRequest,
) -> Result<Value, NativeError> {
    if cli.dry_run {
        return serde_json::to_value(service.prepare(request).await?)
            .map_err(|e| NativeError::invalid(e.to_string()));
    }
    let mut events = service.subscribe();
    let started = service.start(request).await?;
    let task_id = started.task_id;
    let interactive =
        matches!(cli.progress, Progress::Auto) && !cli.json && io::stderr().is_terminal();
    let wait = service.wait_task(&task_id);
    tokio::pin!(wait);
    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(interrupt);
    let mut interrupt_available = true;
    let result: TaskSnapshot = loop {
        tokio::select! {
            snapshot = &mut wait => break snapshot?,
            event = events.recv() => match event {
                Ok(event) if event.task_id == task_id => render_event(&event, cli.progress, interactive),
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break service.wait_task(&task_id).await?,
                _ => {},
            },
            signal = &mut interrupt, if interrupt_available => {
                match signal {
                    Ok(()) => {
                        let _ = service.cancel_task(&task_id)?;
                        // Cancellation is acknowledged at an operation boundary.
                        // Keep the runtime alive until the real outcome arrives.
                        break service.wait_task(&task_id).await?;
                    }
                    Err(_) => interrupt_available = false,
                }
            }
        }
    };
    if interactive {
        eprintln!();
    }
    if result.state == TaskState::Completed {
        Ok(result
            .result
            .unwrap_or_else(|| json!({"task_id": task_id, "state": "completed"})))
    } else {
        Err(result
            .error
            .unwrap_or_else(|| NativeError::new("cancelled", "Operation cancelled")))
    }
}

pub fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().collect();
    if args.len() == 2 && args[1] == "--internal-adb-worker" {
        return match rkdevtool_adb::worker_main() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("ADB worker: {error}");
                ExitCode::FAILURE
            }
        };
    }
    let wants_json = args
        .iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--json");
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(error)
            if wants_json
                && !matches!(
                    error.kind(),
                    clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
                ) =>
        {
            return finish(
                None,
                Err(NativeError::new("invalid_arguments", error.to_string())),
                true,
                2,
            );
        }
        Err(error) => {
            let code = ExitCode::from(error.exit_code() as u8);
            let _ = error.print();
            return code;
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            return finish(
                Some(cli.command.name()),
                Err(NativeError::new("runtime", error.to_string())),
                cli.json,
                1,
            )
        }
    };
    let result = runtime.block_on(execute(&cli));
    finish(Some(cli.command.name()), result, cli.json, 1)
}

fn finish(
    command: Option<&str>,
    result: Result<Value, NativeError>,
    json: bool,
    error_code: u8,
) -> ExitCode {
    let mut stdout = io::stdout().lock();
    let output = if json {
        let envelope = match &result {
            Ok(data) => json!({"ok": true, "command": command, "data": data}),
            Err(error) => json!({"ok": false, "command": command, "error": error}),
        };
        serde_json::to_writer(&mut stdout, &envelope)
            .and_then(|_| writeln!(stdout).map_err(serde_json::Error::io))
    } else {
        match &result {
            Ok(value) if command == Some("adb shell") && value.get("dry_run").is_none() => {
                if value.get("exit_code").is_none_or(Value::is_null) {
                    eprintln!("Remote exit status is unknown: this device uses legacy ADB shell.");
                }
                Ok(())
            }
            Ok(value) => serde_json::to_writer_pretty(&mut stdout, value)
                .and_then(|_| writeln!(stdout).map_err(serde_json::Error::io)),
            Err(error) => {
                eprintln!("error[{}]: {}", error.code, error.message);
                Ok(())
            }
        }
    };
    if let Err(error) = output {
        eprintln!("error: Write result failed: {error}");
        return ExitCode::FAILURE;
    }
    if let Ok(value) = &result {
        if command == Some("adb shell") {
            return adb::shell_exit_code(value);
        }
        ExitCode::SUCCESS
    } else {
        ExitCode::from(error_code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn numeric_addresses_are_explicit_and_checked() {
        assert_eq!(parse_sector("0x2000").unwrap(), 8192);
        assert_eq!(parse_sector("8192").unwrap(), 8192);
        for value in ["", "0x", "-1", "+1", " 1", "18446744073709551616"] {
            assert!(parse_sector(value).is_err());
        }
        assert!(parse_count("0").is_err());
    }
    #[test]
    fn targets_are_required_and_exclusive() {
        assert!(Cli::try_parse_from(["rkdevtool-cli", "wl", "boot.img"]).is_err());
        assert!(Cli::try_parse_from([
            "rkdevtool-cli",
            "wl",
            "boot.img",
            "--partition",
            "boot",
            "--address",
            "0"
        ])
        .is_err());
        let cli = Cli::try_parse_from([
            "rkdevtool-cli",
            "wl",
            "boot.img",
            "--address",
            "0x2000",
            "--json",
            "--progress=jsonl",
        ])
        .unwrap();
        assert!(cli.json);
        assert!(matches!(
            cli.command,
            Command::WriteImage {
                address: Some(8192),
                ..
            }
        ));
    }
    #[test]
    fn erase_requires_consent_before_device_enumeration() {
        let cli = Cli::try_parse_from(["rkdevtool-cli", "ef"]).unwrap();
        assert_eq!(preflight(&cli).unwrap_err().code, "confirmation_required");
        let cli = Cli::try_parse_from(["rkdevtool-cli", "ef", "--dry-run"]).unwrap();
        assert!(preflight(&cli).is_ok());
    }
    #[test]
    fn native_maintenance_commands_have_aliases_and_clear_serial_requires_consent() {
        for (canonical, alias) in [
            ("secure-mode", "rsm"),
            ("clear-serial", "cs"),
            ("switch-usb3", "su3"),
        ] {
            let cli = Cli::try_parse_from(["rkdevtool-cli", alias]).unwrap();
            assert_eq!(cli.command.name(), canonical);
        }
        let clear = Cli::try_parse_from(["rkdevtool-cli", "cs"]).unwrap();
        assert_eq!(preflight(&clear).unwrap_err().code, "confirmation_required");
        for flag in ["--yes", "--dry-run"] {
            let clear = Cli::try_parse_from(["rkdevtool-cli", "cs", flag]).unwrap();
            assert!(preflight(&clear).is_ok());
        }
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("serial.log");
        let export = Cli::try_parse_from(["rkdevtool-cli", "rcl", path.to_str().unwrap()]).unwrap();
        assert_eq!(export.command.name(), "export-serial-log");
        assert!(preflight(&export).is_ok());
        assert!(!path.exists());
        let invalid =
            Cli::try_parse_from(["rkdevtool-cli", "rcl", directory.path().to_str().unwrap()])
                .unwrap();
        assert!(preflight(&invalid).is_err());
    }
    #[test]
    fn maintenance_requests_preserve_the_selected_target_and_output_path() {
        for (alias, operation) in [("cs", "clear_serial"), ("su3", "switch_usb3")] {
            let cli = Cli::try_parse_from(["rkdevtool-cli", alias, "--yes"]).unwrap();
            let request = request(&cli, "selected-board".into(), None).unwrap();
            assert_eq!(
                serde_json::to_value(request).unwrap(),
                json!({"operation":operation,"device_id":"selected-board"}),
            );
        }
        let query = Cli::try_parse_from(["rkdevtool-cli", "rsm"]).unwrap();
        assert_eq!(
            serde_json::to_value(request(&query, "selected-board".into(), None).unwrap()).unwrap(),
            json!({"operation":"query","device_id":"selected-board","query":"secure_mode"}),
        );
        let export = Cli::try_parse_from(["rkdevtool-cli", "rcl", "console.log"]).unwrap();
        assert_eq!(
            serde_json::to_value(request(&export, "selected-board".into(), None).unwrap()).unwrap(),
            json!({"operation":"export_serial_log","device_id":"selected-board","path":"console.log"}),
        );
    }
    #[tokio::test]
    async fn collected_names_resolve_for_loader_and_image_paths() {
        let directory = tempfile::tempdir().unwrap();
        let library = Library::new(directory.path());
        let loader = directory.path().join("rk3399_loader_v1.30.130.bin");
        fs::write(&loader, [9u8; 1024]).unwrap();
        let stored_loader = library
            .add(LOADER_KIND, &loader, None, Some("rk3399"), None, false)
            .await
            .unwrap();
        let image = directory.path().join("p710.img");
        fs::write(&image, [4u8; 2048]).unwrap();
        let stored_image = library
            .add(
                IMAGE_KIND,
                &image,
                None,
                Some("rk3399"),
                Some("25.8"),
                false,
            )
            .await
            .unwrap();
        let root = directory.path().to_str().unwrap();
        let boot = Cli::try_parse_from([
            "rkdevtool-cli",
            "--library-dir",
            root,
            "db",
            "rk3399_loader_v1.30.130",
        ])
        .unwrap();
        assert!(preflight(&boot).is_ok());
        assert_eq!(
            serde_json::to_value(request(&boot, "board".into(), None).unwrap()).unwrap(),
            json!({"operation":"download_loader","device_id":"board","path":stored_loader.path}),
        );
        let write = Cli::try_parse_from([
            "rkdevtool-cli",
            "--library-dir",
            root,
            "wl",
            "p710.img",
            "--partition",
            "boot",
        ])
        .unwrap();
        assert!(preflight(&write).is_ok());
        assert_eq!(
            serde_json::to_value(request(&write, "board".into(), None).unwrap()).unwrap()["path"],
            json!(stored_image.path),
        );
        let missing = Cli::try_parse_from([
            "rkdevtool-cli",
            "--library-dir",
            root,
            "wl",
            "absent.img",
            "--partition",
            "boot",
        ])
        .unwrap();
        assert!(preflight(&missing).is_err());
    }

    #[test]
    fn backup_aliases_and_names_are_stable() {
        let cli = Cli::try_parse_from(["rkdevtool-cli", "bk"]).unwrap();
        assert_eq!(cli.command.name(), "backup");
        assert!(matches!(cli.command, Command::Backup { path: None }));
        assert_eq!(chip_name(&json!({"chip": [51, 51, 57, 57, 0, 0]})), "3399");
        assert_eq!(chip_name(&json!({"chip": [1, 2, 255]})), "0102ff");
        assert_eq!(chip_name(&json!({})), "device");
        assert_eq!(
            chip_name(&json!({"chip": [b'/' as u64, b'*' as u64]})),
            "device"
        );
    }

    #[test]
    fn selection_never_guesses_between_boards() {
        let board = |id: &str| DeviceDescriptor {
            id: id.into(),
            mode: "Loader".into(),
            label: id.into(),
        };
        assert!(select_device(None, &[]).is_err());
        assert_eq!(select_device(None, &[board("a")]).unwrap(), "a");
        assert!(select_device(None, &[board("a"), board("b")]).is_err());
        assert!(select_device(Some("missing"), &[board("a")]).is_err());
    }
    #[test]
    fn every_subcommand_has_a_unique_visible_short_alias() {
        use clap::CommandFactory;
        let command = Cli::command();
        let mut names = std::collections::HashSet::new();
        for subcommand in command.get_subcommands() {
            assert!(names.insert(subcommand.get_name().to_owned()));
            let aliases: Vec<_> = subcommand.get_visible_aliases().collect();
            assert!(
                !aliases.is_empty(),
                "{} has no alias",
                subcommand.get_name()
            );
            assert!(aliases.iter().any(|alias| alias.len() <= 3));
            for alias in aliases {
                assert!(names.insert(alias.to_owned()), "duplicate alias {alias}");
            }
        }
    }
    #[test]
    fn help_contains_terminal_styles_for_headers_and_arguments() {
        use clap::CommandFactory;
        let help = Cli::command().render_help().ansi().to_string();
        assert!(help.contains('\u{1b}'));
        assert!(help.contains("Usage:"));
        assert!(help.contains("--device"));
    }
    #[test]
    fn configuration_paths_and_addresses_match_the_gui_format() {
        let directory = tempfile::tempdir().unwrap();
        let image = directory.path().join("boot.img");
        fs::write(&image, [1u8; 512]).unwrap();
        let config = directory.path().join("download.json");
        fs::write(&config, br#"{"force_by_address":true,"rows":[{"enabled":true,"storage":"EMMC","address":"0000C000","name":"boot","path":"boot.img"}]}"#).unwrap();
        let cli =
            Cli::try_parse_from(["rkdevtool-cli", "di", "--config", config.to_str().unwrap()])
                .unwrap();
        let config = preflight(&cli).unwrap().unwrap();
        assert_eq!(config.rows[0].path, image);
        assert_eq!(parse_row_address(&config.rows[0].address).unwrap(), 0xc000);
        assert_eq!(parse_row_address("00004000").unwrap(), 0x4000);
        assert!(parse_row_address("0x10000000000000000").is_err());
        assert!(parse_row_address("+40").is_err());
    }
    #[test]
    fn progress_jsonl_and_plain_output_are_machine_safe() {
        let mut event = TaskEvent {
            task_id: "task-1".into(),
            sequence: 3,
            kind: "progress".into(),
            progress: Some(rkdevtool_native::TaskProgress {
                stage: "write_partition".into(),
                completed: 1024,
                total: Some(2048),
                partition: Some("boot".into()),
            }),
            message: Some("Writing boot".into()),
            snapshot: None,
        };
        let mut output = Vec::new();
        write_event(&mut output, &event, Progress::Jsonl, true).unwrap();
        let decoded: TaskEvent = serde_json::from_slice(&output).unwrap();
        assert_eq!(decoded.sequence, 3);
        assert_eq!(output.iter().filter(|byte| **byte == b'\n').count(), 1);
        assert!(!output.contains(&0x1b));
        output.clear();
        write_event(&mut output, &event, Progress::Plain, false).unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "write_partition (boot): 1.00 KiB/2.00 KiB\n"
        );
        event.progress.as_mut().unwrap().stage = "download_loader".into();
        let mut output = Vec::new();
        write_event(&mut output, &event, Progress::Plain, false).unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "download_loader (boot): 1.00 KiB/2.00 KiB\n"
        );
        let mut output = Vec::new();
        write_event(&mut output, &event, Progress::Off, true).unwrap();
        assert!(output.is_empty());
    }

    #[test]
    fn byte_progress_stages_use_units_and_rewrite_the_terminal_line() {
        let total = 2 << 20;
        for stage in [
            "download_loader",
            "hash_source",
            "check_source",
            "serial_log",
            "clear_serial",
        ] {
            let mut plain = Vec::new();
            let mut terminal = Vec::new();
            let mut jsonl = Vec::new();
            for (sequence, completed) in [0, 1024, 1 << 20, total].into_iter().enumerate() {
                let event = TaskEvent {
                    task_id: "task-1".into(),
                    sequence: sequence as u64,
                    kind: "progress".into(),
                    progress: Some(rkdevtool_native::TaskProgress {
                        stage: stage.into(),
                        completed,
                        total: Some(total),
                        partition: Some("boot".into()),
                    }),
                    message: Some("Reading source".into()),
                    snapshot: None,
                };
                write_event(&mut plain, &event, Progress::Plain, false).unwrap();
                write_event(&mut terminal, &event, Progress::Auto, true).unwrap();
                write_event(&mut jsonl, &event, Progress::Jsonl, true).unwrap();
            }
            assert_eq!(String::from_utf8(plain).unwrap(), format!(
                "{stage} (boot): 0 B/2.00 MiB\n{stage} (boot): 1.00 KiB/2.00 MiB\n{stage} (boot): 1.00 MiB/2.00 MiB\n{stage} (boot): 2.00 MiB/2.00 MiB\n"
            ));
            assert_eq!(terminal.iter().filter(|byte| **byte == b'\n').count(), 0);
            assert_eq!(terminal.iter().filter(|byte| **byte == b'\r').count(), 4);
            let jsonl = String::from_utf8(jsonl).unwrap();
            assert!(!jsonl.contains('\u{1b}'));
            let progress: Vec<_> = jsonl
                .lines()
                .map(|line| {
                    serde_json::from_str::<TaskEvent>(line)
                        .unwrap()
                        .progress
                        .unwrap()
                })
                .collect();
            assert_eq!(
                progress
                    .iter()
                    .map(|event| event.completed)
                    .collect::<Vec<_>>(),
                [0, 1024, 1 << 20, total]
            );
            assert!(progress
                .iter()
                .all(|event| event.stage == stage && event.total == Some(total)));
        }
    }
}
