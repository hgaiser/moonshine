//! The host's CPU and GPU readings for `GET /api/hardware-metrics` (Rubylight's
//! `HardwareMetricsVersion` 1), which Nightjar shows in its stream overlay.
//!
//! ```json
//! {"version":1,"sampled_at_unix_ms":1797000000000,"interval_ms":1000,
//!  "cpu":{"cpu_usage_percent":12.5},
//!  "gpus":[{"id":0,"name":"NVIDIA GeForce RTX 5080","metrics":{"gpu_usage_percent":40,...}}]}
//! ```
//!
//! The CPU load comes from `/proc/stat`. NVIDIA GPUs are read through NVML
//! (`libnvidia-ml.so.1`, loaded when first asked for); AMD and Intel GPUs through their sysfs
//! files and hwmon. A reading a GPU does not give is left out. Samples are taken when asked for,
//! at most once per [`INTERVAL`]: a poll more often gets the last sample again.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

/// The version of the answer.
pub const VERSION: u32 = 1;

/// How often a new sample is taken at most.
pub const INTERVAL: Duration = Duration::from_secs(1);

/// The CPU's time counters of `/proc/stat`: busy and total.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CpuTimes {
	busy: u64,
	total: u64,
}

impl CpuTimes {
	/// From the first line of `/proc/stat`.
	fn parse(stat: &str) -> Option<Self> {
		let line = stat.lines().next()?;
		let mut fields = line.split_whitespace();
		if fields.next()? != "cpu" {
			return None;
		}
		let values: Vec<u64> = fields.take(8).map(|field| field.parse().ok()).collect::<Option<_>>()?;
		if values.len() < 5 {
			return None;
		}
		// user nice system idle iowait irq softirq steal: idle and iowait are not busy.
		let total: u64 = values.iter().sum();
		let idle = values[3] + values[4];
		Some(Self {
			busy: total - idle,
			total,
		})
	}

	fn read() -> Option<Self> {
		Self::parse(&std::fs::read_to_string("/proc/stat").ok()?)
	}

	/// The busy share since `earlier`, in percent.
	fn usage_since(self, earlier: Self) -> Option<f64> {
		let total = self.total.checked_sub(earlier.total).filter(|total| *total > 0)?;
		let busy = self.busy.saturating_sub(earlier.busy);
		Some((busy as f64 * 100.0 / total as f64).min(100.0))
	}
}

/// What a GPU's readings come from.
enum Source {
	/// An AMD or Intel GPU's sysfs device directory.
	Sysfs {
		device: PathBuf,
		energy: Option<(u64, Instant)>,
	},
	/// An NVIDIA GPU, by its NVML index.
	Nvml(u32),
}

struct Gpu {
	name: String,
	source: Source,
}

struct State {
	cpu: Option<CpuTimes>,
	last: Option<(Instant, Value)>,
	gpus: Option<Vec<Gpu>>,
	nvml: Option<nvml::Nvml>,
}

/// Takes the samples.
pub struct Sampler {
	state: Mutex<State>,
	sysfs: PathBuf,
}

impl Default for Sampler {
	fn default() -> Self {
		Self::new("/sys/class/drm")
	}
}

impl Sampler {
	fn new(sysfs: impl Into<PathBuf>) -> Self {
		Self {
			state: Mutex::new(State {
				cpu: None,
				last: None,
				gpus: None,
				nvml: None,
			}),
			sysfs: sysfs.into(),
		}
	}

	/// The answer of `/api/hardware-metrics`: a new sample, or the last one when it is recent.
	pub fn sample(&self) -> Value {
		let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
		let now = Instant::now();
		if let Some((at, sample)) = &state.last
			&& now.duration_since(*at) < INTERVAL
		{
			return sample.clone();
		}

		let mut cpu = Map::new();
		let times = CpuTimes::read();
		if let (Some(times), Some(earlier)) = (times, state.cpu) {
			if let Some(usage) = times.usage_since(earlier) {
				cpu.insert("cpu_usage_percent".to_string(), json!(round(usage)));
			}
		} else if let Some(earlier) = times {
			// The first sample measures a short while.
			std::thread::sleep(Duration::from_millis(100));
			if let Some(usage) = CpuTimes::read().and_then(|times| times.usage_since(earlier)) {
				cpu.insert("cpu_usage_percent".to_string(), json!(round(usage)));
			}
		}
		state.cpu = CpuTimes::read().or(times);

		if state.gpus.is_none() {
			let (gpus, nvml) = find_gpus(&self.sysfs);
			state.gpus = Some(gpus);
			state.nvml = nvml;
		}
		let State { gpus, nvml, .. } = &mut *state;
		let gpus: Vec<Value> = gpus
			.iter_mut()
			.flatten()
			.enumerate()
			.map(|(id, gpu)| {
				let metrics = match &mut gpu.source {
					Source::Sysfs { device, energy } => sysfs_metrics(device, energy, now),
					Source::Nvml(index) => nvml.as_ref().map(|nvml| nvml.metrics(*index)).unwrap_or_default(),
				};
				json!({ "id": id, "name": gpu.name, "metrics": metrics })
			})
			.collect();

		let sampled_at = SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.map(|since| since.as_millis() as u64)
			.unwrap_or(0);
		let sample = json!({
			"version": VERSION,
			"sampled_at_unix_ms": sampled_at,
			"interval_ms": INTERVAL.as_millis() as u64,
			"cpu": cpu,
			"gpus": gpus,
		});
		state.last = Some((now, sample.clone()));
		sample
	}
}

fn round(value: f64) -> f64 {
	(value * 10.0).round() / 10.0
}

/// The GPUs: NVIDIA's through NVML, the others through sysfs.
fn find_gpus(sysfs: &Path) -> (Vec<Gpu>, Option<nvml::Nvml>) {
	let mut gpus = Vec::new();
	let mut cards: Vec<(u32, PathBuf)> = std::fs::read_dir(sysfs)
		.into_iter()
		.flatten()
		.flatten()
		.filter_map(|entry| {
			let name = entry.file_name().into_string().ok()?;
			let number = name.strip_prefix("card")?.parse().ok()?;
			Some((number, entry.path().join("device")))
		})
		.collect();
	cards.sort();
	let mut nvidia = false;
	for (number, device) in cards {
		let vendor = read_trimmed(&device.join("vendor")).unwrap_or_default();
		let name = match vendor.as_str() {
			"0x1002" => "AMD GPU",
			"0x8086" => "Intel GPU",
			"0x10de" => {
				nvidia = true;
				continue;
			},
			_ => continue,
		};
		let name = read_trimmed(&device.join("product_name"))
			.filter(|name| !name.is_empty())
			.unwrap_or_else(|| format!("{name} (card{number})"));
		gpus.push(Gpu {
			name,
			source: Source::Sysfs { device, energy: None },
		});
	}
	let nvml = if nvidia { nvml::Nvml::load() } else { None };
	if let Some(nvml) = &nvml {
		for index in 0..nvml.count() {
			gpus.push(Gpu {
				name: nvml.name(index).unwrap_or_else(|| "NVIDIA GPU".to_string()),
				source: Source::Nvml(index),
			});
		}
	}
	(gpus, nvml)
}

fn read_trimmed(path: &Path) -> Option<String> {
	std::fs::read_to_string(path).ok().map(|text| text.trim().to_string())
}

fn read_number(path: &Path) -> Option<f64> {
	read_trimmed(path)?.parse().ok()
}

/// The first hwmon directory of a device.
fn hwmon(device: &Path) -> Option<PathBuf> {
	let mut dirs: Vec<PathBuf> = std::fs::read_dir(device.join("hwmon"))
		.ok()?
		.flatten()
		.map(|entry| entry.path())
		.collect();
	dirs.sort();
	dirs.into_iter().next()
}

/// The hwmon temperature with this label (amdgpu: `edge`, `junction`, `mem`), in °C.
fn temperature(hwmon: &Path, label: &str) -> Option<f64> {
	(1..=8)
		.find_map(|n| {
			let found = read_trimmed(&hwmon.join(format!("temp{n}_label")))?;
			(found == label).then(|| read_number(&hwmon.join(format!("temp{n}_input"))))?
		})
		.map(|millidegrees| millidegrees / 1000.0)
}

/// The readings of an AMD or Intel GPU.
fn sysfs_metrics(device: &Path, energy: &mut Option<(u64, Instant)>, now: Instant) -> Map<String, Value> {
	let mut metrics = Map::new();
	let mut put = |key: &str, value: Option<f64>| {
		if let Some(value) = value.filter(|value| value.is_finite() && *value >= 0.0) {
			metrics.insert(key.to_string(), json!(round(value)));
		}
	};
	put("gpu_usage_percent", read_number(&device.join("gpu_busy_percent")));
	let used = read_number(&device.join("mem_info_vram_used"));
	let total = read_number(&device.join("mem_info_vram_total"));
	put("gpu_vram_used_mb", used.map(|bytes| bytes / (1024.0 * 1024.0)));
	put(
		"gpu_vram_usage_percent",
		used.zip(total.filter(|total| *total > 0.0))
			.map(|(used, total)| used * 100.0 / total),
	);
	// Intel: the GPU's clock in the card's directory.
	put(
		"gpu_clock_mhz",
		device
			.parent()
			.and_then(|card| read_number(&card.join("gt_cur_freq_mhz"))),
	);
	if let Some(hwmon) = hwmon(device) {
		let edge = temperature(&hwmon, "edge").or_else(|| read_number(&hwmon.join("temp1_input")).map(|t| t / 1000.0));
		put("gpu_temperature_c", edge);
		put("gpu_hotspot_temperature_c", temperature(&hwmon, "junction"));
		put("gpu_memory_temperature_c", temperature(&hwmon, "mem"));
		put("gpu_fan_rpm", read_number(&hwmon.join("fan1_input")));
		let pwm_max = read_number(&hwmon.join("pwm1_max")).unwrap_or(255.0);
		put(
			"gpu_fan_percent",
			read_number(&hwmon.join("pwm1"))
				.filter(|_| pwm_max > 0.0)
				.map(|pwm| pwm * 100.0 / pwm_max),
		);
		put("gpu_voltage_mv", read_number(&hwmon.join("in0_input")));
		// amdgpu: sclk and mclk in Hz.
		for n in 1..=2 {
			let label = read_trimmed(&hwmon.join(format!("freq{n}_label")));
			let mhz = read_number(&hwmon.join(format!("freq{n}_input"))).map(|hz| hz / 1_000_000.0);
			match label.as_deref() {
				Some("sclk") => put("gpu_clock_mhz", mhz),
				Some("mclk") => put("gpu_memory_clock_mhz", mhz),
				_ => {},
			}
		}
		// Power in µW, as an average or now; Intel gives energy in µJ instead.
		let power = read_number(&hwmon.join("power1_average")).or_else(|| read_number(&hwmon.join("power1_input")));
		if let Some(power) = power {
			put("gpu_power_w", Some(power / 1_000_000.0));
		} else if let Some(joules) =
			read_trimmed(&hwmon.join("energy1_input")).and_then(|text| text.parse::<u64>().ok())
		{
			if let Some((earlier, at)) = *energy {
				let seconds = now.duration_since(at).as_secs_f64();
				if seconds > 0.0 && joules >= earlier {
					put("gpu_power_w", Some((joules - earlier) as f64 / 1_000_000.0 / seconds));
				}
			}
			*energy = Some((joules, now));
		}
	}
	metrics
}

/// The part of NVML the readings need, loaded at run time.
mod nvml {
	use std::ffi::{c_char, c_uint, c_void};

	use libloading::{Library, Symbol};
	use serde_json::{Map, Value, json};

	type Device = *mut c_void;
	type Return = c_uint;
	const SUCCESS: Return = 0;
	const TEMPERATURE_GPU: c_uint = 0;
	const CLOCK_GRAPHICS: c_uint = 0;
	const CLOCK_MEM: c_uint = 2;

	#[repr(C)]
	#[derive(Default)]
	struct Utilization {
		gpu: c_uint,
		memory: c_uint,
	}

	#[repr(C)]
	#[derive(Default)]
	struct Memory {
		total: u64,
		free: u64,
		used: u64,
	}

	pub struct Nvml {
		/// Never unloaded: NVML keeps threads of its own, which would crash in an unloaded library.
		library: &'static Library,
	}

	impl Nvml {
		/// Load NVML and start it, or `None` without it.
		pub fn load() -> Option<Self> {
			// SAFETY: NVML is the NVIDIA driver's own library; loading it runs no foreign init.
			let library = unsafe { Library::new("libnvidia-ml.so.1") }
				.map_err(|e| tracing::debug!("NVML is not available: {e}"))
				.ok()?;
			let nvml = Self {
				library: Box::leak(Box::new(library)),
			};
			// SAFETY: `nvmlInit_v2` takes no arguments.
			let init: Symbol<unsafe extern "C" fn() -> Return> = unsafe { nvml.library.get(b"nvmlInit_v2\0") }.ok()?;
			// SAFETY: as above.
			if unsafe { init() } != SUCCESS {
				tracing::debug!("NVML did not start.");
				return None;
			}
			Some(nvml)
		}

		pub fn count(&self) -> u32 {
			let mut count: c_uint = 0;
			// SAFETY: the function writes one unsigned int.
			let ok = unsafe {
				self.library
					.get::<unsafe extern "C" fn(*mut c_uint) -> Return>(b"nvmlDeviceGetCount_v2\0")
					.is_ok_and(|get| get(&mut count) == SUCCESS)
			};
			if ok { count } else { 0 }
		}

		fn device(&self, index: u32) -> Option<Device> {
			let mut device: Device = std::ptr::null_mut();
			// SAFETY: the function writes one device handle.
			let ok = unsafe {
				self.library
					.get::<unsafe extern "C" fn(c_uint, *mut Device) -> Return>(b"nvmlDeviceGetHandleByIndex_v2\0")
					.is_ok_and(|get| get(index, &mut device) == SUCCESS)
			};
			ok.then_some(device)
		}

		pub fn name(&self, index: u32) -> Option<String> {
			let device = self.device(index)?;
			let mut name = [0 as c_char; 96];
			// SAFETY: the function writes at most `length` bytes, NUL included.
			let ok = unsafe {
				self.library
					.get::<unsafe extern "C" fn(Device, *mut c_char, c_uint) -> Return>(b"nvmlDeviceGetName\0")
					.is_ok_and(|get| get(device, name.as_mut_ptr(), name.len() as c_uint) == SUCCESS)
			};
			if !ok {
				return None;
			}
			// SAFETY: NVML wrote a NUL-terminated string into `name`.
			let name = unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) };
			Some(name.to_string_lossy().into_owned())
		}

		/// One `unsigned int` reading with one argument of its own (or none).
		fn reading(&self, symbol: &[u8], device: Device, argument: Option<c_uint>) -> Option<c_uint> {
			let mut value: c_uint = 0;
			// SAFETY: these functions write one unsigned int.
			let ok = unsafe {
				match argument {
					Some(argument) => self
						.library
						.get::<unsafe extern "C" fn(Device, c_uint, *mut c_uint) -> Return>(symbol)
						.is_ok_and(|get| get(device, argument, &mut value) == SUCCESS),
					None => self
						.library
						.get::<unsafe extern "C" fn(Device, *mut c_uint) -> Return>(symbol)
						.is_ok_and(|get| get(device, &mut value) == SUCCESS),
				}
			};
			ok.then_some(value)
		}

		pub fn metrics(&self, index: u32) -> Map<String, Value> {
			let mut metrics = Map::new();
			let Some(device) = self.device(index) else {
				return metrics;
			};
			let mut put = |key: &str, value: Option<f64>| {
				if let Some(value) = value {
					metrics.insert(key.to_string(), json!(value));
				}
			};
			let mut utilization = Utilization::default();
			// SAFETY: the function writes one `nvmlUtilization_t`.
			let ok = unsafe {
				self.library
					.get::<unsafe extern "C" fn(Device, *mut Utilization) -> Return>(b"nvmlDeviceGetUtilizationRates\0")
					.is_ok_and(|get| get(device, &mut utilization) == SUCCESS)
			};
			put("gpu_usage_percent", ok.then_some(f64::from(utilization.gpu)));
			let temperature = self.reading(b"nvmlDeviceGetTemperature\0", device, Some(TEMPERATURE_GPU));
			put("gpu_temperature_c", temperature.map(f64::from));
			let clock = self.reading(b"nvmlDeviceGetClockInfo\0", device, Some(CLOCK_GRAPHICS));
			put("gpu_clock_mhz", clock.map(f64::from));
			let memory_clock = self.reading(b"nvmlDeviceGetClockInfo\0", device, Some(CLOCK_MEM));
			put("gpu_memory_clock_mhz", memory_clock.map(f64::from));
			let power = self.reading(b"nvmlDeviceGetPowerUsage\0", device, None);
			put("gpu_power_w", power.map(|milliwatts| f64::from(milliwatts) / 1000.0));
			let fan = self.reading(b"nvmlDeviceGetFanSpeed\0", device, None);
			put("gpu_fan_percent", fan.map(f64::from));
			let mut memory = Memory::default();
			// SAFETY: the function writes one `nvmlMemory_t`.
			let ok = unsafe {
				self.library
					.get::<unsafe extern "C" fn(Device, *mut Memory) -> Return>(b"nvmlDeviceGetMemoryInfo\0")
					.is_ok_and(|get| get(device, &mut memory) == SUCCESS)
			};
			if ok {
				put("gpu_vram_used_mb", Some((memory.used / (1024 * 1024)) as f64));
				if memory.total > 0 {
					put(
						"gpu_vram_usage_percent",
						Some(((memory.used as f64 * 1000.0 / memory.total as f64).round()) / 10.0),
					);
				}
			}
			let mut encoder: [c_uint; 2] = [0; 2];
			// SAFETY: the function writes the utilization and the sampling period.
			let ok = unsafe {
				self.library
					.get::<unsafe extern "C" fn(Device, *mut c_uint, *mut c_uint) -> Return>(
						b"nvmlDeviceGetEncoderUtilization\0",
					)
					.is_ok_and(|get| {
						let [utilization, period] = &mut encoder;
						get(device, utilization, period) == SUCCESS
					})
			};
			put("gpu_encoder_percent", ok.then_some(f64::from(encoder[0])));
			metrics
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_cpu_usage_is_the_busy_share() {
		let earlier = CpuTimes::parse("cpu  100 0 100 700 100 0 0 0 0 0\ncpu0 1 2 3 4").unwrap();
		assert_eq!(earlier, CpuTimes { busy: 200, total: 1000 });
		let later = CpuTimes::parse("cpu  200 0 200 1300 300 0 0 0 0 0").unwrap();
		assert_eq!(later.usage_since(earlier), Some(20.0));
		assert_eq!(earlier.usage_since(earlier), None);
		assert!(CpuTimes::parse("intr 1 2 3").is_none());
	}

	#[test]
	fn an_amd_gpu_is_read_from_sysfs() {
		let dir = tempfile::tempdir().unwrap();
		let device = dir.path().join("card1/device");
		let hwmon = device.join("hwmon/hwmon3");
		std::fs::create_dir_all(&hwmon).unwrap();
		std::fs::create_dir_all(dir.path().join("card1-DP-1")).unwrap();
		let write = |path: PathBuf, text: &str| std::fs::write(path, text).unwrap();
		write(device.join("vendor"), "0x1002\n");
		write(device.join("gpu_busy_percent"), "37\n");
		write(device.join("mem_info_vram_used"), "2147483648\n");
		write(device.join("mem_info_vram_total"), "17179869184\n");
		write(hwmon.join("temp1_label"), "edge\n");
		write(hwmon.join("temp1_input"), "51000\n");
		write(hwmon.join("temp2_label"), "junction\n");
		write(hwmon.join("temp2_input"), "63500\n");
		write(hwmon.join("power1_average"), "123000000\n");
		write(hwmon.join("pwm1"), "51\n");
		write(hwmon.join("freq1_label"), "sclk\n");
		write(hwmon.join("freq1_input"), "2400000000\n");

		let sampler = Sampler::new(dir.path());
		let sample = sampler.sample();
		assert_eq!(sample["version"], 1);
		assert_eq!(sample["interval_ms"], 1000);
		let gpus = sample["gpus"].as_array().unwrap();
		assert_eq!(gpus.len(), 1);
		assert_eq!(gpus[0]["name"], "AMD GPU (card1)");
		let metrics = &gpus[0]["metrics"];
		assert_eq!(metrics["gpu_usage_percent"], 37.0);
		assert_eq!(metrics["gpu_vram_used_mb"], 2048.0);
		assert_eq!(metrics["gpu_vram_usage_percent"], 12.5);
		assert_eq!(metrics["gpu_temperature_c"], 51.0);
		assert_eq!(metrics["gpu_hotspot_temperature_c"], 63.5);
		assert_eq!(metrics["gpu_power_w"], 123.0);
		assert_eq!(metrics["gpu_fan_percent"], 20.0);
		assert_eq!(metrics["gpu_clock_mhz"], 2400.0);
		assert!(metrics.get("gpu_fan_rpm").is_none());
		// A poll within the interval gets the same sample.
		assert_eq!(sampler.sample(), sample);
	}
}
