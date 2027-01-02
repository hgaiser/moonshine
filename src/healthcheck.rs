use std::ffi::{CStr, CString};
use std::io::IsTerminal;
use std::io::Write;
use std::os::linux::fs::MetadataExt;
use std::os::unix::io::OwnedFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use pixelforge::{BitDepth, ChromaFormat, Codec, VideoContext};

use crate::gpu::GpuContext;

use crate::config::Config;
use crate::session::stream::video::KcmpProbe;
use crate::usb::vhci::{self, Vhci};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckOutcome {
	Passed,
	Warning,
	Failed,
}

#[derive(Debug, Clone)]
pub struct CheckResult {
	pub name: &'static str,
	pub outcome: CheckOutcome,
	pub message: String,
	pub duration_ms: u64,
}

#[derive(Debug)]
pub struct HealthReport {
	pub checks: Vec<CheckResult>,
	pub all_fatal_passed: bool,
	pub supported_codecs: u32,
	pub hdr_supported: bool,
	/// Whether the GPU runs PyroWave, which only the browser stream offers. Kept out of
	/// `supported_codecs`, which Moonlight clients see.
	pub pyrowave_supported: bool,
	pub dma_buf_supported: bool,
	pub gpu_name: String,
	pub duration: Duration,
}

/// GPU capability results produced by [`probe_capabilities`].
///
/// Unlike [`run_healthcheck`], this only runs the GPU/codec/HDR/DMA-BUF probes
/// and does not gate startup on the full set of checks, so it can be invoked
/// even when the full health check is skipped. DMA-BUF support is still
/// captured because the video pipeline cannot encode without it.
pub struct Capabilities {
	pub supported_codecs: u32,
	pub hdr_supported: bool,
	pub pyrowave_supported: bool,
	pub dma_buf_supported: bool,
	pub gpu_name: String,
}

// Codec mode support bitmask values — single source of truth, also used by the
// webserver to build the advertised `ServerCodecModeSupport` bitmask from the
// probed `report.supported_codecs`.
pub const CODEC_H264: u32 = 0x00000001;
pub const CODEC_HEVC: u32 = 0x00000100;
pub const CODEC_HEVC_MAIN10: u32 = 0x00000200;
pub const CODEC_AV1_MAIN8: u32 = 0x00010000;
pub const CODEC_AV1_MAIN10: u32 = 0x00020000;
pub const CODEC_H264_HIGH_8444: u32 = 0x00040000;
pub const CODEC_HEVC_REXT_8444: u32 = 0x00080000;
pub const CODEC_HEVC_REXT_10444: u32 = 0x00100000;
pub const CODEC_AV1_HIGH_8444: u32 = 0x00200000;
pub const CODEC_AV1_HIGH_10444: u32 = 0x00400000;
// PyroWave, as Nightjar reads it from `ServerCodecModeSupport`.
pub const CODEC_PYROWAVE: u32 = 0x00800000;
pub const CODEC_PYROWAVE_444: u32 = 0x01000000;
pub const CODEC_PYROWAVE_MAIN10: u32 = 0x02000000;
pub const CODEC_PYROWAVE_MAIN10_444: u32 = 0x04000000;

/// The PyroWave bits of `ServerCodecModeSupport`: 8-bit with a GPU that runs PyroWave, 10-bit
/// with HDR as well.
pub fn pyrowave_codecs(pyrowave_supported: bool, hdr_supported: bool) -> u32 {
	match (pyrowave_supported, hdr_supported) {
		(false, _) => 0,
		(true, false) => CODEC_PYROWAVE | CODEC_PYROWAVE_444,
		(true, true) => CODEC_PYROWAVE | CODEC_PYROWAVE_444 | CODEC_PYROWAVE_MAIN10 | CODEC_PYROWAVE_MAIN10_444,
	}
}

impl HealthReport {
	fn add(&mut self, name: &'static str, outcome: CheckOutcome, message: String, duration_ms: u64) {
		if outcome == CheckOutcome::Failed {
			self.all_fatal_passed = false;
		}
		self.checks.push(CheckResult {
			name,
			outcome,
			message,
			duration_ms,
		});
	}

	fn add_passed(&mut self, name: &'static str, message: String, duration_ms: u64) {
		self.add(name, CheckOutcome::Passed, message, duration_ms);
	}

	fn add_failed(&mut self, name: &'static str, message: String, duration_ms: u64) {
		self.add(name, CheckOutcome::Failed, message, duration_ms);
	}

	fn add_warn(&mut self, name: &'static str, message: String, duration_ms: u64) {
		self.add(name, CheckOutcome::Warning, message, duration_ms);
	}
}

/// Return `(all_fatal_passed, fatal_count, warning_count)`.
pub fn health_summary(report: &HealthReport) -> (bool, usize, usize) {
	let fatal = report
		.checks
		.iter()
		.filter(|c| c.outcome == CheckOutcome::Failed)
		.count();
	let warn = report
		.checks
		.iter()
		.filter(|c| c.outcome == CheckOutcome::Warning)
		.count();
	(report.all_fatal_passed, fatal, warn)
}

pub fn log_health_report(report: &HealthReport) {
	iter_checks(report, |outcome, name, msg| match outcome {
		CheckOutcome::Passed => {
			tracing::debug!("{:>15}  OK   {msg}", name);
		},
		CheckOutcome::Failed => {
			tracing::error!("{:>15}  FAIL\n{msg}", name);
		},
		CheckOutcome::Warning => {
			tracing::warn!("{:>15}  WARN\n{msg}", name);
		},
	});

	let (passed, fatal, warn) = health_summary(report);
	if passed {
		if warn > 0 {
			tracing::debug!(
				"Health checks passed in {}ms ({} warnings).",
				report.duration.as_millis(),
				warn
			);
		} else {
			tracing::debug!("Health checks passed in {}ms.", report.duration.as_millis());
		}
	} else {
		tracing::error!(
			"Health checks FAILED in {}ms ({} errors, {} warnings). Fix issues above or use --no-health-check.",
			report.duration.as_millis(),
			fatal,
			warn,
		);
	}
}

/// Invoke `f` for every check with its outcome, name and message.
fn iter_checks(report: &HealthReport, mut f: impl FnMut(CheckOutcome, &str, &str)) {
	for check in &report.checks {
		f(check.outcome, check.name, &check.message);
	}
}

/// Run the health check and log the results to the console.
pub fn print_health_report(report: &HealthReport) {
	let tty = std::io::stdout().is_terminal();
	let (red, green, yellow, reset) = if tty {
		("\x1b[31m", "\x1b[32m", "\x1b[33m", "\x1b[m")
	} else {
		("", "", "", "")
	};

	iter_checks(report, |outcome, name, msg| match outcome {
		CheckOutcome::Passed => {
			println!("  {green}OK{reset}    {:>15}  {msg}", name);
		},
		CheckOutcome::Failed => {
			println!("  {red}FAIL{reset}  {:>15}", name);
			for line in msg.lines() {
				println!("        {line}");
			}
		},
		CheckOutcome::Warning => {
			println!("  {yellow}WARN{reset}  {:>15}", name);
			for line in msg.lines() {
				println!("        {line}");
			}
		},
	});

	let (passed, fatal, warn) = health_summary(report);
	println!();
	if passed {
		if warn > 0 {
			println!(
				"{green}Health checks passed{reset} in {}ms ({} warnings).",
				report.duration.as_millis(),
				warn
			);
		} else {
			println!(
				"{green}All health checks passed{reset} in {}ms.",
				report.duration.as_millis()
			);
		}
	} else {
		println!(
			"{red}Health checks FAILED{reset} in {}ms ({} errors, {} warnings).",
			report.duration.as_millis(),
			fatal,
			warn,
		);
	}
}

/// Probe GPU capabilities and HDR support without the full health check.
///
/// Runs the render-node, renderer, Vulkan, codec and DMA-BUF probes and records
/// their results. This is the value-producing part of [`run_healthcheck`] and
/// is invoked unconditionally so the server always advertises real capabilities.
///
/// The probes use `gpu`'s Vulkan objects, the ones the sessions use.
pub fn probe_capabilities(config: Option<&Config>, gpu: &GpuContext) -> Capabilities {
	let gpu_config = config.map(|c| c.compositor.gpu.clone()).unwrap_or(None);

	let mut report = HealthReport {
		checks: Vec::new(),
		all_fatal_passed: true,
		supported_codecs: 0,
		hdr_supported: false,
		pyrowave_supported: false,
		dma_buf_supported: false,
		gpu_name: String::new(),
		duration: Duration::ZERO,
	};

	run_gpu_checks(&mut report, &gpu_config, gpu);

	Capabilities {
		supported_codecs: report.supported_codecs,
		hdr_supported: report.hdr_supported,
		pyrowave_supported: report.pyrowave_supported,
		dma_buf_supported: report.dma_buf_supported,
		gpu_name: report.gpu_name,
	}
}

/// Run the GPU/codec/HDR probes and record their results into `report`.
fn run_gpu_checks(report: &mut HealthReport, gpu_config: &Option<String>, gpu: &GpuContext) {
	let render_node = check_render_nodes(report, gpu_config);
	let render_node_open = check_render_node_open(report, gpu_config, render_node.as_ref());
	// Prefer the configured/accessible node over the first discovered one, so
	// the renderer probe (HDR detection) runs on the GPU the compositor will use.
	let renderer_result = check_renderer(report, render_node_open.as_ref().or(render_node.as_ref()), gpu);
	let vk_context = check_vulkan(report, gpu);
	check_codecs(report, vk_context.as_ref());
	report.dma_buf_supported = check_dmabuf(report, vk_context.as_ref());
	check_wsi_layer(report);

	if let Some(ref ctx) = vk_context {
		let props = ctx.device_properties();
		let name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) }
			.to_string_lossy()
			.to_string();
		report.gpu_name = name;
	} else if let Some((ref name, _, _)) = renderer_result {
		report.gpu_name = name.clone();
	}

	if let Some((_, hdr, _)) = &renderer_result {
		report.hdr_supported = *hdr;
	}
}

/// Whether the port check binds the configured ports.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PortCheck {
	/// Bind each port to find conflicts. Use this before the server listens.
	Probe,
	/// Do not bind. Use this while the server runs: it holds the ports itself.
	Skip,
}

/// Run all checks. The GPU probes use `gpu`'s Vulkan objects, the ones the
/// sessions use.
pub fn run_healthcheck(config: Option<&Config>, gpu: &GpuContext, ports: PortCheck) -> HealthReport {
	let started = Instant::now();

	let gpu_config = config.map(|c| c.compositor.gpu.clone()).unwrap_or(None);

	let mut report = HealthReport {
		checks: Vec::new(),
		all_fatal_passed: true,
		supported_codecs: 0,
		hdr_supported: false,
		pyrowave_supported: false,
		dma_buf_supported: false,
		gpu_name: String::new(),
		duration: Duration::ZERO,
	};

	// --- GPU checks ---

	run_gpu_checks(&mut report, &gpu_config, gpu);

	// --- External dependencies ---

	check_xwayland(&mut report);
	check_xdg_runtime(&mut report);
	if config.is_none_or(|config| config.inhibit_sleep) {
		check_inhibit(&mut report);
	}
	check_kcmp(&mut report);

	// --- Ports (requires config) ---

	if let Some(config) = config {
		match ports {
			PortCheck::Probe => check_ports(&mut report, config),
			PortCheck::Skip => report_ports_in_use(&mut report, config),
		}
	}

	check_uinput(&mut report);
	check_uhid(&mut report);
	check_vhci(&mut report);
	check_input_group(&mut report);

	if let Some(config) = config {
		check_dirs(&mut report, config);
	}
	check_sandbox(&mut report);
	check_audio_server(&mut report);

	report.duration = started.elapsed();
	report
}

// ---------------------------------------------------------------------------
// GPU helpers
// ---------------------------------------------------------------------------

fn group_name_of(path: &Path) -> String {
	let Ok(meta) = std::fs::metadata(path) else {
		return "unknown".into();
	};
	let gid = meta.st_gid();
	let grp = unsafe { libc::getgrgid(gid) };
	if grp.is_null() {
		format!("gid {gid}")
	} else {
		unsafe { CStr::from_ptr((*grp).gr_name) }.to_string_lossy().into_owned()
	}
}

/// GID of a group by name, or `None` if it doesn't exist.
fn group_gid(name: &str) -> Option<libc::gid_t> {
	let cname = CString::new(name).ok()?;
	let grp = unsafe { libc::getgrnam(cname.as_ptr()) };
	if grp.is_null() {
		None
	} else {
		Some(unsafe { (*grp).gr_gid })
	}
}

/// Whether the current process is a member of the given group (primary or supplementary).
fn is_member_of_group(name: &str) -> bool {
	let Some(gid) = group_gid(name) else {
		return false;
	};
	if rustix::process::getgid().as_raw() == gid {
		return true;
	}
	rustix::process::getgroups().is_ok_and(|groups| groups.iter().any(|g| g.as_raw() == gid))
}

fn check_render_nodes(report: &mut HealthReport, _gpu_config: &Option<String>) -> Option<PathBuf> {
	let start = Instant::now();
	let dri = Path::new("/dev/dri");
	if !dri.exists() {
		report.add_failed(
			"Render nodes",
			"  No /dev/dri directory found.\n  Ensure the GPU kernel DRM driver is loaded and /dev/dri exists.\n  Ubuntu: `sudo ubuntu-drivers autoinstall` (or install matching kernel/firmware)\n  Fedora: `sudo dnf install mesa-dri-drivers`\n  Arch: `sudo pacman -S mesa`".into(),
			start.elapsed().as_millis() as u64,
		);
		return None;
	}

	let mut entries: Vec<_> = match std::fs::read_dir(dri) {
		Ok(e) => e
			.filter_map(|e| e.ok())
			.filter(|e| {
				e.file_name()
					.to_str()
					.map(|n| n.starts_with("renderD"))
					.unwrap_or(false)
			})
			.collect(),
		Err(e) => {
			report.add_failed(
				"Render nodes",
				format!("  Cannot read /dev/dri: {e}\n  Check directory permissions."),
				start.elapsed().as_millis() as u64,
			);
			return None;
		},
	};

	entries.sort_by_key(|e| e.file_name());

	if entries.is_empty() {
		report.add_failed(
			"Render nodes",
			"  No render nodes found in /dev/dri.\n  Install GPU drivers with render node support.\n  Ubuntu: `sudo ubuntu-drivers autoinstall`\n  Fedora: `sudo dnf install mesa-dri-drivers`\n  Arch: `sudo pacman -S mesa`".into(),
			start.elapsed().as_millis() as u64,
		);
		return None;
	}

	let names: Vec<String> = entries
		.iter()
		.map(|e| e.file_name().to_string_lossy().into_owned())
		.collect();
	report.add_passed("Render nodes", names.join(", "), start.elapsed().as_millis() as u64);

	Some(entries[0].path())
}

fn check_render_node_open(
	report: &mut HealthReport,
	gpu_config: &Option<String>,
	fallback_node: Option<&PathBuf>,
) -> Option<PathBuf> {
	let start = Instant::now();
	let node = match find_render_node(gpu_config) {
		Ok(n) => n,
		Err(e) => {
			// When a GPU was explicitly configured but could not be resolved, this
			// is a real misconfiguration: the compositor will fail to start with it
			// even if the probe below passes on a fallback node. Record it as a
			// failure so startup gating matches runtime behavior.
			if gpu_config.is_some() {
				let cfg = gpu_config.as_deref().unwrap_or("<unknown>");
				match fallback_node {
					Some(fb) => {
						report.add_failed(
							"GPU config",
							format!(
								"  Configured GPU `{}` could not be resolved: {}\n  Falling back to {} for the remaining checks, but the compositor will fail to start with this configuration.",
								cfg,
								e,
								fb.display()
							),
							start.elapsed().as_millis() as u64,
						);
					},
					None => {
						report.add_failed(
							"GPU config",
							format!(
								"  Configured GPU `{}` could not be resolved: {}\n  No usable render node found.",
								cfg, e
							),
							start.elapsed().as_millis() as u64,
						);
						return None;
					},
				}
			}
			// No explicit config (or config invalid but a fallback exists): proceed
			// with the fallback node.
			fallback_node?.clone()
		},
	};

	match std::fs::OpenOptions::new().read(true).write(true).open(&node) {
		Ok(_fd) => {
			let group = group_name_of(&node);
			report.add_passed(
				"Render access",
				format!("{} (owned by group '{group}')", node.display()),
				start.elapsed().as_millis() as u64,
			);
			Some(node)
		},
		Err(e) => {
			let group = group_name_of(&node);
			report.add_failed(
				"Render access",
				format!(
					"  Cannot open {}: {e}\n  The node is owned by group '{group}'.\n  Add your user to this group: `sudo usermod -aG {group} $USER`\n  Then log out and back in, or use systemd service with SupplementaryGroups={group}.",
					node.display(),
				),
				start.elapsed().as_millis() as u64,
			);
			None
		},
	}
}

/// Create the compositor's renderer (smithay's Vulkan renderer, as ferriscope
/// does) on `node` and report its queue and render formats.
///
/// Returns the GPU name, whether the renderer can draw into an HDR format, and
/// the renderable format names.
fn check_renderer(
	report: &mut HealthReport,
	node: Option<&PathBuf>,
	gpu: &GpuContext,
) -> Option<(String, bool, Vec<String>)> {
	use smithay::backend::{
		allocator::{Fourcc, dmabuf::Dmabuf},
		drm::{DrmDeviceFd, DrmNode},
		renderer::{Bind, vulkan::VulkanRenderer},
		vulkan::PhysicalDevice,
	};

	const NAME: &str = "Renderer";
	let start = Instant::now();
	let node = node?;
	let fail = |report: &mut HealthReport, message: String| {
		report.add_failed(NAME, message, start.elapsed().as_millis() as u64);
		None
	};

	let render_fd = match std::fs::OpenOptions::new().read(true).write(true).open(node) {
		Ok(fd) => fd,
		Err(e) => return fail(report, format!("  Cannot open render node for the renderer probe: {e}")),
	};
	let drm_node = match render_fd
		.metadata()
		.map_err(|e| e.to_string())
		.and_then(|meta| DrmNode::from_dev_id(meta.st_rdev()).map_err(|e| e.to_string()))
	{
		Ok(drm_node) => drm_node,
		Err(e) => return fail(report, format!("  {} is not a DRM node: {e}", node.display())),
	};
	let instance = match gpu.compositor_instance() {
		Ok(instance) => instance,
		Err(e) => return fail(report, format!("  Failed to create a Vulkan instance: {e}")),
	};
	let phd = match PhysicalDevice::enumerate(instance.smithay()) {
		Ok(mut devices) => devices.find(|phd| {
			phd.render_node().ok().flatten() == Some(drm_node) || phd.primary_node().ok().flatten() == Some(drm_node)
		}),
		Err(e) => return fail(report, format!("  Failed to enumerate Vulkan devices: {e:?}")),
	};
	let Some(phd) = phd else {
		return fail(report, format!("  No Vulkan device for {}", node.display()));
	};
	let drm = DrmDeviceFd::new(smithay::utils::DeviceFd::from(OwnedFd::from(render_fd)));
	let renderer = match VulkanRenderer::new(&phd, Some(drm)) {
		Ok(renderer) => renderer,
		Err(e) => {
			return fail(
				report,
				format!(
					"  Failed to create the Vulkan renderer: {e:?}\n  The compositor needs Vulkan 1.3 with VK_EXT_image_drm_format_modifier, push descriptors and storage images without format."
				),
			);
		},
	};

	let render_formats = Bind::<Dmabuf>::supported_formats(&renderer).unwrap_or_default();
	let mut format_names: Vec<String> = render_formats.iter().map(|f| format!("{:?}", f.code)).collect();
	format_names.sort();
	format_names.dedup();
	// The formats ferriscope picks for HDR output (`pick_hdr_format`).
	let hdr_supported = render_formats.iter().any(|f| {
		matches!(
			f.code,
			Fourcc::Abgr2101010 | Fourcc::Xbgr2101010 | Fourcc::Abgr16161616f | Fourcc::Xbgr16161616f
		)
	});

	let gpu_name = phd.name().to_string();
	let queue = if renderer.is_dedicated_compute_queue() {
		format!("compute-only queue family {}", renderer.queue_family_index())
	} else {
		format!(
			"queue family {} (no compute-only family)",
			renderer.queue_family_index()
		)
	};
	let msg = format!(
		"{gpu_name}, {queue} ({}, formats: {})",
		if hdr_supported { "HDR-capable" } else { "SDR-only" },
		format_names.join(", ")
	);

	report.add_passed(NAME, msg, start.elapsed().as_millis() as u64);
	Some((gpu_name, hdr_supported, format_names))
}

fn check_vulkan(report: &mut HealthReport, gpu: &GpuContext) -> Option<VideoContext> {
	let start = Instant::now();
	match gpu.video_context() {
		Ok(ctx) => {
			let props = ctx.device_properties();
			let device_name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) }
				.to_string_lossy()
				.to_string();
			let driver_version = props.driver_version;
			let api_version = props.api_version;
			let msg = format!(
				"{device_name}, driver {}.{}.{}, Vulkan {}.{}.{}",
				vk_version_major(driver_version),
				vk_version_minor(driver_version),
				vk_version_patch(driver_version),
				vk_version_major(api_version),
				vk_version_minor(api_version),
				vk_version_patch(api_version),
			);
			report.add_passed("Vulkan", msg, start.elapsed().as_millis() as u64);
			Some(ctx)
		},
		Err(e) => {
			let msg = format!(
				"  Failed to initialize Vulkan: {e}\n  Ensure Vulkan drivers with video encode support are installed.\n  Requires NVIDIA RTX 20xx+, AMD RDNA2+, or Intel Arc.\n  Ubuntu: `sudo ubuntu-drivers autoinstall`\n  Fedora: `sudo dnf install vulkan-loader mesa-vulkan-drivers`\n  Arch: `sudo pacman -S vulkan-icd-loader vulkan-mesa-layer`"
			);
			report.add_failed("Vulkan", msg, start.elapsed().as_millis() as u64);
			None
		},
	}
}

fn check_codecs(report: &mut HealthReport, context: Option<&VideoContext>) {
	let start = Instant::now();
	let ctx = match context {
		Some(c) => c,
		None => {
			report.add_failed(
				"Codecs",
				"  Skipped (Vulkan check failed).".into(),
				start.elapsed().as_millis() as u64,
			);
			return;
		},
	};

	let mut supported = 0u32;
	let mut names = Vec::new();
	let mut unsupported = Vec::new();

	// Each entry is a (codec, chroma, bit depth) mode advertised to clients. Probe the
	// encoder for the exact profile each one needs: GPUs differ (AMD VCN has no 4:4:4,
	// NVIDIA has no AV1 4:4:4), so advertising by codec alone makes clients fail later.
	let modes: &[(Codec, ChromaFormat, BitDepth, u32, &str)] = &[
		(Codec::H264, ChromaFormat::Yuv420, BitDepth::Eight, CODEC_H264, "H.264"),
		(
			Codec::H264,
			ChromaFormat::Yuv444,
			BitDepth::Eight,
			CODEC_H264_HIGH_8444,
			"H.264 4:4:4",
		),
		(Codec::H265, ChromaFormat::Yuv420, BitDepth::Eight, CODEC_HEVC, "HEVC"),
		(
			Codec::H265,
			ChromaFormat::Yuv420,
			BitDepth::Ten,
			CODEC_HEVC_MAIN10,
			"HEVC 10-bit",
		),
		(
			Codec::H265,
			ChromaFormat::Yuv444,
			BitDepth::Eight,
			CODEC_HEVC_REXT_8444,
			"HEVC 4:4:4",
		),
		(
			Codec::H265,
			ChromaFormat::Yuv444,
			BitDepth::Ten,
			CODEC_HEVC_REXT_10444,
			"HEVC 4:4:4 10-bit",
		),
		(
			Codec::AV1,
			ChromaFormat::Yuv420,
			BitDepth::Eight,
			CODEC_AV1_MAIN8,
			"AV1",
		),
		(
			Codec::AV1,
			ChromaFormat::Yuv420,
			BitDepth::Ten,
			CODEC_AV1_MAIN10,
			"AV1 10-bit",
		),
		(
			Codec::AV1,
			ChromaFormat::Yuv444,
			BitDepth::Eight,
			CODEC_AV1_HIGH_8444,
			"AV1 4:4:4",
		),
		(
			Codec::AV1,
			ChromaFormat::Yuv444,
			BitDepth::Ten,
			CODEC_AV1_HIGH_10444,
			"AV1 4:4:4 10-bit",
		),
	];
	for &(codec, pixel_format, bit_depth, bit, name) in modes {
		if ctx.supports_encode_format(codec, pixel_format, bit_depth) {
			supported |= bit;
			names.push(name);
		} else if ctx.supports_encode(codec) {
			unsupported.push(name);
		}
	}

	report.supported_codecs = supported;

	// PyroWave runs on compute shaders, for the browser stream and Nightjar clients.
	report.pyrowave_supported = ctx.supports_pyrowave();
	if report.pyrowave_supported {
		names.push("PyroWave (browser and Nightjar)");
	}

	if names.is_empty() {
		report.add_failed(
			"Codecs",
			"  No video encode codec supported (H.264, HEVC, AV1).\n  GPU driver may be outdated or missing Vulkan Video extensions.\n  Update to the latest GPU driver.".into(),
			start.elapsed().as_millis() as u64,
		);
	} else {
		let mut message = names.join(", ");
		if !unsupported.is_empty() {
			message.push_str(&format!("\n  Not supported by this GPU: {}.", unsupported.join(", ")));
		}
		report.add_passed("Codecs", message, start.elapsed().as_millis() as u64);
	}
}

fn check_dmabuf(report: &mut HealthReport, context: Option<&VideoContext>) -> bool {
	let start = Instant::now();
	let ctx = match context {
		Some(c) => c,
		None => {
			report.add_failed(
				"DMA-BUF",
				"  Skipped (Vulkan check failed).".into(),
				start.elapsed().as_millis() as u64,
			);
			return false;
		},
	};

	let instance = ctx.instance();
	let physical_device = ctx.physical_device();

	let extensions = match unsafe { instance.enumerate_device_extension_properties(physical_device) } {
		Ok(exts) => exts,
		Err(e) => {
			report.add_failed(
				"DMA-BUF",
				format!("  Failed to enumerate Vulkan device extensions: {e}"),
				start.elapsed().as_millis() as u64,
			);
			return false;
		},
	};

	let has_ext = |name: &CStr| -> bool {
		extensions.iter().any(|ext| {
			let ext_name = unsafe { CStr::from_ptr(ext.extension_name.as_ptr()) };
			ext_name == name
		})
	};

	let has_ext_mem_fd = has_ext(ash::khr::external_memory_fd::NAME);
	let has_drm_mod = has_ext(ash::ext::image_drm_format_modifier::NAME);

	if has_ext_mem_fd && has_drm_mod {
		report.add_passed(
			"DMA-BUF",
			"VK_KHR_external_memory_fd, VK_EXT_image_drm_format_modifier".into(),
			start.elapsed().as_millis() as u64,
		);
		true
	} else {
		let mut missing = Vec::new();
		if !has_ext_mem_fd {
			missing.push("VK_KHR_external_memory_fd");
		}
		if !has_drm_mod {
			missing.push("VK_EXT_image_drm_format_modifier");
		}
		report.add_failed(
			"DMA-BUF",
			format!(
				"  Missing extensions: {}\n  DMA-BUF import is required for zero-copy video encoding.\n  Update GPU drivers to the latest version.",
				missing.join(", ")
			),
			start.elapsed().as_millis() as u64,
		);
		false
	}
}

fn vk_version_major(v: u32) -> u32 {
	v >> 22
}

fn vk_version_minor(v: u32) -> u32 {
	(v >> 12) & 0x3ff
}

fn vk_version_patch(v: u32) -> u32 {
	v & 0xfff
}

// ---------------------------------------------------------------------------
// External dependencies
// ---------------------------------------------------------------------------

fn check_xwayland(report: &mut HealthReport) {
	let start = Instant::now();
	match which::which("Xwayland") {
		Ok(path) => {
			report.add_passed(
				"Xwayland",
				path.display().to_string(),
				start.elapsed().as_millis() as u64,
			);
		},
		Err(_) => {
			report.add_warn(
				"Xwayland",
				"  Xwayland not found in PATH.\n  Ubuntu: `sudo apt install xwayland`\n  Fedora: `sudo dnf install xorg-x11-server-Xwayland`\n  Arch: `sudo pacman -S xorg-x11-server`".into(),
				start.elapsed().as_millis() as u64,
			);
		},
	}
}

fn check_xdg_runtime(report: &mut HealthReport) {
	let start = Instant::now();
	match std::env::var("XDG_RUNTIME_DIR") {
		Ok(dir) => {
			let path = Path::new(&dir);
			if !path.is_dir() {
				report.add_failed(
					"Runtime dir",
					format!(
						"  XDG_RUNTIME_DIR ({dir}) is not a directory.\n  Ensure XDG_RUNTIME_DIR points to a valid runtime directory:\n  export XDG_RUNTIME_DIR=/run/user/$(id -u)"
					),
					start.elapsed().as_millis() as u64,
				);
			} else {
				// Quick writability test: try to create a temp file.
				let test = path.join(".moonshine-healthcheck-test");
				match std::fs::File::create(&test).and_then(|mut f| f.write_all(b"x")) {
					Ok(_) => {
						let _ = std::fs::remove_file(&test);
						report.add_passed("Runtime dir", dir, start.elapsed().as_millis() as u64);
					},
					Err(e) => {
						report.add_failed(
							"Runtime dir",
							format!(
								"  Cannot write to XDG_RUNTIME_DIR ({dir}): {e}\n  Check permissions on the runtime directory."
							),
							start.elapsed().as_millis() as u64,
						);
					},
				}
			}
		},
		Err(_) => {
			report.add_failed(
				"Runtime dir",
				"  XDG_RUNTIME_DIR is not set.\n  Set: export XDG_RUNTIME_DIR=/run/user/$(id -u)".into(),
				start.elapsed().as_millis() as u64,
			);
		},
	}
}

fn check_inhibit(report: &mut HealthReport) {
	let start = Instant::now();

	let conn = match zbus::blocking::Connection::system() {
		Ok(conn) => conn,
		Err(e) => {
			report.add_warn(
				"Sleep inhibit",
				format!("  Cannot connect to system D-Bus: {e}\n  systemd-logind may not be running."),
				start.elapsed().as_millis() as u64,
			);
			return;
		},
	};

	let msg = match conn.call_method(
		Some("org.freedesktop.login1"),
		"/org/freedesktop/login1",
		Some("org.freedesktop.login1.Manager"),
		"Inhibit",
		&("sleep", "Moonshine", "healthcheck", "block"),
	) {
		Ok(msg) => msg,
		Err(e) => {
			report.add_warn(
				"Sleep inhibit",
				format!("  Cannot acquire sleep inhibit: {e}\n  Add your user to the 'moonshine' group: `sudo usermod -aG moonshine $USER`\n  Then log out and back in."),
				start.elapsed().as_millis() as u64,
			);
			return;
		},
	};

	let fd = match msg.data().fds().first() {
		Some(fd) => fd,
		None => {
			report.add_warn(
				"Sleep inhibit",
				"  logind returned no file descriptor in inhibit response.".into(),
				start.elapsed().as_millis() as u64,
			);
			return;
		},
	};

	let Ok(_fd) = rustix::io::dup(fd) else {
		report.add_warn(
			"Sleep inhibit",
			"  Failed to duplicate inhibit file descriptor.".into(),
			start.elapsed().as_millis() as u64,
		);
		return;
	};

	report.add_passed(
		"Sleep inhibit",
		"Can acquire logind sleep inhibit (user in moonshine group, polkit rules ok)".into(),
		start.elapsed().as_millis() as u64,
	);
}

/// Where the gamepad isolation rule can be installed.
const ISOLATION_RULE_PATHS: &[&str] = &[
	"/usr/lib/udev/rules.d/72-moonshine-isolation.rules",
	"/etc/udev/rules.d/72-moonshine-isolation.rules",
	"/run/udev/rules.d/72-moonshine-isolation.rules",
];

/// The application sandbox: bubblewrap and a test sandbox (fatal, as every application runs in a
/// sandbox), the udev rule that keeps the session's pads from the desktop's user, and the
/// `moonshine` group that rule gives them to.
/// Each session runs a PipeWire and a WirePlumber of its own: the applications' audio server.
fn check_audio_server(report: &mut HealthReport) {
	let start = Instant::now();
	match crate::session::stream::audio::pipewire::daemon::check_wireplumber() {
		Ok((major, minor, patch)) => report.add_passed(
			"Audio server",
			format!("pipewire and WirePlumber {major}.{minor}.{patch} are installed"),
			start.elapsed().as_millis() as u64,
		),
		Err(e) => report.add_failed(
			"Audio server",
			format!(
				"  {e}. Each session runs its own pipewire and wireplumber for the applications' audio.\n  \
				 Debian/Ubuntu: `sudo apt install pipewire wireplumber`\n  \
				 Fedora: `sudo dnf install pipewire wireplumber`\n  \
				 Arch: `sudo pacman -S pipewire wireplumber`"
			),
			start.elapsed().as_millis() as u64,
		),
	}
}

fn check_sandbox(report: &mut HealthReport) {
	let start = Instant::now();
	let elapsed = |start: Instant| start.elapsed().as_millis() as u64;

	let bwrap = match crate::sandbox::check() {
		Ok(bwrap) => bwrap,
		Err(e) => {
			report.add_failed("Sandbox", format!("  {e}"), elapsed(start));
			return;
		},
	};
	report.add_passed(
		"Sandbox",
		format!("bubblewrap works ({})", bwrap.display()),
		elapsed(start),
	);

	let start = Instant::now();
	if !ISOLATION_RULE_PATHS.iter().any(|path| Path::new(path).exists()) {
		report.add_warn(
			"Gamepad isolation",
			"  The rule 72-moonshine-isolation.rules is not installed. Games in the sandbox see only the stream's gamepads, but the desktop's user also gets them.\n  Install dist/72-moonshine-isolation.rules to /etc/udev/rules.d/ and run `sudo udevadm control --reload`.".into(),
			elapsed(start),
		);
		return;
	}
	let in_group = group_gid("moonshine").is_some_and(|gid| {
		// SAFETY: getgroups with a buffer that is large enough (asked first).
		let count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
		let mut groups = vec![0 as libc::gid_t; count.max(0) as usize];
		let count = unsafe { libc::getgroups(groups.len() as libc::c_int, groups.as_mut_ptr()) };
		groups.truncate(count.max(0) as usize);
		// SAFETY: plain syscalls.
		groups.contains(&gid) || unsafe { libc::getegid() } == gid || unsafe { libc::getgid() } == gid
	});
	if in_group {
		report.add_passed(
			"Gamepad isolation",
			"The rule is installed, and Moonshine runs in the moonshine group".into(),
			elapsed(start),
		);
	} else {
		report.add_warn(
			"Gamepad isolation",
			"  The rule gives the stream's gamepads to the moonshine group, but Moonshine does not run in it, so games cannot open them.\n  The service runs with the group. When you run Moonshine yourself, add your user to it: `sudo usermod -aG moonshine $USER` (then the desktop's games also get the stream's gamepads).".into(),
			elapsed(start),
		);
	}
}

fn check_kcmp(report: &mut HealthReport) {
	/// Explains the fallback when `kcmp(2)` is unavailable.
	const FALLBACK: &str = "  The DMA-BUF import cache compares inode numbers instead (needs Linux 5.3 or later).";

	let start = Instant::now();
	let probe = KcmpProbe::get();
	let duration_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);

	let error = match probe {
		KcmpProbe::Available => {
			report.add_passed("kcmp(2)", "Available".into(), duration_ms);
			return;
		},
		KcmpProbe::NoProbeFile(e) => {
			report.add_failed(
				"kcmp(2)",
				format!("  Cannot open /dev/null for kcmp(2) probe: {e}"),
				duration_ms,
			);
			return;
		},
		KcmpProbe::Unavailable(error) => error,
	};

	match error.raw_os_error() {
		Some(libc::ENOSYS) => report.add_warn(
			"kcmp(2)",
			format!(
				"  kcmp(2) not available: {error}\n  Kernel was compiled without CONFIG_CHECKPOINT_RESTORE.\n{FALLBACK}"
			),
			duration_ms,
		),
		Some(libc::EPERM) => report.add_warn(
			"kcmp(2)",
			format!(
				"  kcmp(2) not available: {error}\n  kcmp(2) is blocked by a seccomp filter (e.g. Flatpak/container).\n{FALLBACK}"
			),
			duration_ms,
		),
		_ => report.add_failed(
			"kcmp(2)",
			format!("  kcmp(2) not available: {error}\n  kcmp(2) is required for DMA-BUF import cache validation."),
			duration_ms,
		),
	}
}

// ---------------------------------------------------------------------------
// Ports
// ---------------------------------------------------------------------------

/// Report the configured ports as held by the running server. Binding them
/// again would always fail.
fn report_ports_in_use(report: &mut HealthReport, config: &Config) {
	let message = format!(
		"Moonshine is listening: HTTP({}), HTTPS({}), RTSP({}), Video UDP({}), Audio UDP({}), Control UDP({})",
		config.webserver.port,
		config.webserver.port_https,
		config.stream.port,
		config.stream.video.port,
		config.stream.audio.port,
		config.stream.control.port,
	);
	report.add_passed("Ports", message, 0);
}

fn check_ports(report: &mut HealthReport, config: &Config) {
	let start = Instant::now();

	let ports: &[(u16, &str, bool)] = &[
		(config.webserver.port, "HTTP", true),
		(config.webserver.port_https, "HTTPS", true),
		(config.stream.port, "RTSP", true),
		(config.stream.video.port, "Video UDP", false),
		(config.stream.audio.port, "Audio UDP", false),
		(config.stream.control.port, "Control UDP", false),
	];

	let mut failed = Vec::new();
	let mut ok_list = Vec::new();

	for &(port, name, is_tcp) in ports {
		let result = if is_tcp {
			std::net::TcpListener::bind((config.address.as_str(), port)).map(|_| ())
		} else {
			std::net::UdpSocket::bind((config.address.as_str(), port)).map(|_| ())
		};

		match result {
			Ok(_) => ok_list.push(format!("{name}({port})")),
			Err(e) => failed.push(format!("{name} port {port}: {e}")),
		}
	}

	if failed.is_empty() {
		report.add_passed("Ports", ok_list.join(", "), start.elapsed().as_millis() as u64);
	} else {
		let mut msg = "  Port conflicts detected:\n".to_string();
		for f in &failed {
			msg.push_str(&format!("    {f}\n"));
		}
		msg.push_str(&format!("  Available ports: {}", ok_list.join(", ")));
		report.add_failed("Ports", msg, start.elapsed().as_millis() as u64);
	}
}

// ---------------------------------------------------------------------------
// Warning checks
// ---------------------------------------------------------------------------

/// Whether a kernel module is loaded (also true for modules built into the kernel).
fn kernel_module_loaded(name: &str) -> bool {
	Path::new("/sys/module").join(name).exists()
}

fn check_uinput(report: &mut HealthReport) {
	let start = Instant::now();
	match std::fs::OpenOptions::new().write(true).open("/dev/uinput") {
		Ok(_fd) => {
			report.add_passed("uinput", "Writable".into(), start.elapsed().as_millis() as u64);
		},
		Err(e) => {
			let msg = if kernel_module_loaded("uinput") {
				format!(
					"  Cannot access /dev/uinput: {e}\n  \
					 The uinput module is loaded, so this is a permissions problem.\n  \
					 Ensure the udev rules are installed: 60-moonshine.rules in /etc/udev/rules.d/ (or /usr/lib/udev/rules.d/ from a package)\n  \
					 And that your user is in the 'input' group: `sudo usermod -aG input $USER`\n  \
					 Then log out and back in (or reboot)."
				)
			} else {
				format!(
					"  Cannot access /dev/uinput: {e}\n  \
					 The uinput kernel module is not loaded.\n  \
					 Load it now: `sudo modprobe uinput`\n  \
					 Persistent: the moonshine package ships a modules-load.d drop-in\n  \
					 (moonshine.conf) that loads it at boot."
				)
			};
			report.add_warn("uinput", msg, start.elapsed().as_millis() as u64);
		},
	}
}

fn check_uhid(report: &mut HealthReport) {
	let start = Instant::now();
	match std::fs::OpenOptions::new().write(true).open("/dev/uhid") {
		Ok(_fd) => {
			report.add_passed("uhid", "Writable".into(), start.elapsed().as_millis() as u64);
		},
		Err(e) => {
			let msg = if kernel_module_loaded("uhid") {
				format!(
					"  Cannot access /dev/uhid: {e}\n  \
					 The uhid module is loaded, so this is a permissions problem.\n  \
					 Ensure the udev rules are installed: 60-moonshine.rules in /etc/udev/rules.d/ (or /usr/lib/udev/rules.d/ from a package)\n  \
					 And that your user is in the 'input' group: `sudo usermod -aG input $USER`\n  \
					 Then log out and back in (or reboot)."
				)
			} else {
				format!(
					"  Cannot access /dev/uhid: {e}\n  \
					 The uhid kernel module is not loaded.\n  \
					 Load it now: `sudo modprobe uhid`\n  \
					 Persistent: the moonshine package ships a modules-load.d drop-in\n  \
					 (moonshine.conf) that loads it at boot."
				)
			};
			report.add_warn("uhid", msg, start.elapsed().as_millis() as u64);
		},
	}
}

/// The driver of the wired virtual gamepads.
fn check_vhci(report: &mut HealthReport) {
	let start = Instant::now();
	if Vhci::new(vhci::CONTROLLER).available() {
		report.add_passed("vhci-hcd", "Writable".into(), start.elapsed().as_millis() as u64);
		return;
	}
	const EFFECT: &str = "Without it, PlayStation, Switch and Steam controllers are no USB devices in streams: some games may miss them or their haptics.";
	let msg = if kernel_module_loaded("vhci_hcd") {
		format!(
			"  Cannot write to {}/attach and detach\n  \
			 {EFFECT}\n  \
			 The vhci-hcd module is loaded, so this is a permissions problem.\n  \
			 Ensure the udev rules are installed: 60-moonshine.rules in /etc/udev/rules.d/ (or /usr/lib/udev/rules.d/ from a package)\n  \
			 And that Moonshine runs with the 'moonshine' group.",
			vhci::CONTROLLER
		)
	} else {
		format!(
			"  The vhci-hcd kernel module is not loaded.\n  \
			 {EFFECT}\n  \
			 Load it now: `sudo modprobe vhci-hcd`\n  \
			 Persistent: the moonshine package ships a modules-load.d drop-in\n  \
			 (moonshine.conf) that loads it at boot."
		)
	};
	report.add_warn("vhci-hcd", msg, start.elapsed().as_millis() as u64);
}

fn check_input_group(report: &mut HealthReport) {
	let start = Instant::now();
	if is_member_of_group("input") {
		report.add_passed(
			"input group",
			"User is in the 'input' group; streamed games can read virtual gamepads when headless.".into(),
			start.elapsed().as_millis() as u64,
		);
	} else {
		report.add_warn(
			"input group",
			"  The user is not a member of the 'input' group.\n  \
			 When streaming headless (no active desktop session), streamed games need this group\n  \
			 to read the virtual gamepads that moonshine creates.\n  \
			 Add yourself to the group and log out and back in (or reboot):\n  \
			 `sudo usermod -aG input $USER`\n  \
			 If you always stream while a desktop session is active, this is not required: the\n  \
			 active seat user is granted access to input devices via ACLs (uaccess)."
				.into(),
			start.elapsed().as_millis() as u64,
		);
	}
}

fn check_wsi_layer(report: &mut HealthReport) {
	let start = Instant::now();

	let entry = match unsafe { ash::Entry::load() } {
		Ok(e) => e,
		Err(_) => {
			report.add_failed(
				"WSI layer",
				"  Skipped (Vulkan check failed).".into(),
				start.elapsed().as_millis() as u64,
			);
			return;
		},
	};

	let layers = match unsafe { entry.enumerate_instance_layer_properties() } {
		Ok(l) => l,
		Err(_) => {
			report.add_warn(
				"WSI layer",
				"  Could not enumerate Vulkan instance layers.".into(),
				start.elapsed().as_millis() as u64,
			);
			return;
		},
	};

	let found = layers.iter().any(|l| {
		l.layer_name_as_c_str()
			.is_ok_and(|name| name.to_bytes() == b"VK_LAYER_FERRISCOPE_wsi_x86_64")
	});

	if found {
		report.add_passed("WSI layer", String::new(), start.elapsed().as_millis() as u64);
	} else {
		report.add_warn(
			"WSI layer",
			"  Not found in Vulkan instance layers.\n  Install the ferriscope-wsi Vulkan layer (ferriscope: tools/install-wsi.sh).\n  Games will render through XWayland (higher latency, no direct scanout).".into(),
			start.elapsed().as_millis() as u64,
		);
	}
}

fn check_dirs(report: &mut HealthReport, config: &Config) {
	let start = Instant::now();

	let mut failed = Vec::new();

	// Pure read-only check: verify each required directory either exists and is
	// writable, or its parent is writable so the daemon can create it at startup.
	// We intentionally do NOT create directories here (a healthcheck should be
	// side-effect free and must not mask permission issues).
	let check_dir = |dir: &Path, label: &str, failed: &mut Vec<String>| {
		if dir.exists() {
			let test = dir.join(".moonshine-healthcheck-test");
			if let Err(e) = std::fs::File::create(&test).and_then(|mut f| f.write_all(b"x")) {
				failed.push(format!("{label} {}: {e}", dir.display()));
			} else {
				let _ = std::fs::remove_file(&test);
			}
		} else if let Some(parent) = dir.parent() {
			let test = parent.join(".moonshine-healthcheck-test");
			if let Err(e) = std::fs::File::create(&test).and_then(|mut f| f.write_all(b"x")) {
				failed.push(format!(
					"{label} {} does not exist and cannot be created (parent not writable): {e}",
					dir.display()
				));
			} else {
				let _ = std::fs::remove_file(&test);
			}
		} else {
			failed.push(format!("{label} {} has no parent directory", dir.display()));
		}
	};

	// Check state directory
	let state_dir = dirs::data_dir()
		.map(|d| d.join("moonshine"))
		.unwrap_or_else(|| PathBuf::from("/var/lib/moonshine"));
	check_dir(&state_dir, "State dir", &mut failed);

	// Check cert/key directories
	let cert_dir = config.webserver.certificate.parent();
	let key_dir = config.webserver.private_key.parent();
	for dir in [cert_dir, key_dir].iter().flatten() {
		check_dir(dir, "Config dir", &mut failed);
	}

	if failed.is_empty() {
		report.add_passed(
			"Config dirs",
			format!(
				"{}, {}",
				state_dir.display(),
				cert_dir.map(|d| d.display().to_string()).unwrap_or_default()
			),
			start.elapsed().as_millis() as u64,
		);
	} else {
		report.add_warn(
			"Config dirs",
			format!(
				"  Directory issues:\n    {}\n  Check permissions.",
				failed.join("\n    ")
			),
			start.elapsed().as_millis() as u64,
		);
	}
}

// ---------------------------------------------------------------------------
// Shared utility: find the appropriate DRM render node
// ---------------------------------------------------------------------------

/// Find the appropriate DRM render node, respecting GPU config and env override.
pub(crate) fn find_render_node(gpu_config: &Option<String>) -> Result<PathBuf, String> {
	if let Ok(node) = std::env::var("MOONSHINE_RENDER_NODE") {
		return Ok(PathBuf::from(node));
	}

	let dri_path = Path::new("/dev/dri");
	if !dri_path.exists() {
		return Err("No /dev/dri directory found".to_string());
	}

	let mut entries: Vec<_> = std::fs::read_dir(dri_path)
		.map_err(|e| format!("Failed to read /dev/dri: {e}"))?
		.filter_map(|entry| entry.ok())
		.filter(|entry| {
			entry
				.file_name()
				.to_str()
				.map(|name| name.starts_with("renderD"))
				.unwrap_or(false)
		})
		.collect();

	entries.sort_by_key(|e| e.file_name());

	if entries.is_empty() {
		return Err("No render node found in /dev/dri".to_string());
	}

	let get_device_info = |entry: &std::fs::DirEntry| -> Option<(String, String)> {
		let file_name = entry.file_name();
		let name = file_name.to_str()?;
		let device_path = Path::new("/sys/class/drm").join(name).join("device/uevent");
		let content = std::fs::read_to_string(device_path).ok()?;
		Some((name.to_string(), content))
	};

	if let Some(config_str) = gpu_config {
		let path = Path::new(config_str);
		if path.is_absolute() {
			if path.exists() {
				return Ok(path.to_path_buf());
			}
			return Err(format!("Configured GPU path does not exist: {config_str}"));
		}

		for entry in &entries {
			if let Some((name, uevent)) = get_device_info(entry) {
				if name == *config_str {
					return Ok(entry.path());
				}
				if uevent.to_lowercase().contains(&config_str.to_lowercase()) {
					return Ok(entry.path());
				}
			}
		}

		return Err(format!("No GPU found matching configuration: {config_str}"));
	}

	let mut best_node = None;
	let mut best_score: i32 = -1;

	for entry in &entries {
		let score = if let Some((_, uevent)) = get_device_info(entry) {
			if uevent.contains("PCI_ID=10DE") {
				100
			} else if uevent.contains("PCI_ID=1002") {
				50
			} else {
				0
			}
		} else {
			0
		};

		if score > best_score {
			best_score = score;
			best_node = Some(entry.path());
		}
	}

	Ok(best_node.unwrap_or_else(|| entries[0].path()))
}
