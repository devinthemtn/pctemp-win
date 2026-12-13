//! Reads hardware readings from LibreHardwareMonitor's built-in web server
//! (Options → Remote Web Server → Run), which serves `/data.json`.

use serde_json::Value;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Everything the widget can show. `None` = LHM has no such sensor on this PC.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Readings {
    /// °C
    pub cpu_temp: Option<f32>,
    pub gpu_temp: Option<f32>,
    pub disk_temp: Option<f32>,
    /// Percent.
    pub cpu_load: Option<f32>,
    pub gpu_load: Option<f32>,
    pub mem_used: Option<f32>,
    pub disk_used: Option<f32>,
    pub battery: Option<f32>,
    /// GB free on the first drive LHM lists.
    pub disk_free: Option<f32>,
    /// Bytes per second, busiest network adapter.
    pub net_down: Option<f32>,
}

/// `None` = LibreHardwareMonitor is not reachable.
pub type Shared = Arc<Mutex<Option<Readings>>>;

struct Sensor {
    name: String,
    identifier: String,
    /// LHM's sensor type: Temperature, Load, Data, Throughput, Level, ...
    kind: String,
    /// Data in GB and Throughput in bytes/s, whatever unit LHM used.
    value: f32,
}

impl Sensor {
    fn is(&self, kind: &str) -> bool {
        self.kind == kind || self.identifier.contains(&format!("/{}/", kind.to_lowercase()))
    }
}

const CPU_PREFERRED: &[&str] = &["CPU Package", "Core (Tctl/Tdie)", "Core (Tctl)", "Core Max", "CPU Core"];

fn is_cpu(id: &str) -> bool {
    id.starts_with("/intelcpu/") || id.starts_with("/amdcpu/") || id.starts_with("/cpu/")
}

fn is_gpu(id: &str) -> bool {
    // e.g. /gpu-nvidia/0, /gpu-amd/0, /gpu-intel-integrated/...
    id.starts_with("/gpu-")
}

fn is_disk(id: &str) -> bool {
    ["/nvme/", "/hdd/", "/ssd/", "/ata/", "/storage/"].iter().any(|p| id.starts_with(p))
}

/// "/nvme/0/data/31" -> "/nvme/0/"
fn device(id: &str) -> String {
    let parts: Vec<&str> = id.split('/').collect();
    format!("/{}/{}/", parts.get(1).unwrap_or(&""), parts.get(2).unwrap_or(&""))
}

fn pick(sensors: &[Sensor]) -> Readings {
    let find = |kind: &str, id: fn(&str) -> bool, names: &[&str]| -> Option<f32> {
        names.iter().find_map(|want| {
            sensors.iter().find(|s| s.is(kind) && id(&s.identifier) && s.name == *want).map(|s| s.value)
        })
    };
    let temps = |id: fn(&str) -> bool| -> Vec<&Sensor> {
        sensors.iter().filter(|s| s.is("Temperature") && id(&s.identifier) && s.value > 0.0).collect()
    };

    let cpu_temps = temps(is_cpu);
    let cpu_temp = CPU_PREFERRED
        .iter()
        .find_map(|want| cpu_temps.iter().find(|s| s.name == *want))
        .map(|s| s.value)
        .or_else(|| cpu_temps.iter().map(|s| s.value).reduce(f32::max));

    let gpu_temps = temps(is_gpu);
    let gpu_temp = gpu_temps.iter().find(|s| s.name == "GPU Core").or_else(|| gpu_temps.first()).map(|s| s.value);

    // Disk: the first drive LHM lists that reports its free space.
    let disk = sensors.iter().find(|s| s.is("Data") && is_disk(&s.identifier) && s.name == "Free Space");
    let dev = disk.map(|s| device(&s.identifier));
    let on_disk = |s: &&Sensor| dev.as_deref().is_none_or(|d| s.identifier.starts_with(d));
    let disk_free = disk.map(|s| s.value);
    let disk_total = sensors.iter().filter(on_disk).find(|s| s.is("Data") && s.name == "Total Space").map(|s| s.value);
    let disk_used = match (disk_free, disk_total) {
        (Some(free), Some(total)) if total > 0.0 => Some((1.0 - free / total) * 100.0),
        _ => sensors.iter().filter(on_disk).find(|s| s.is("Load") && is_disk(&s.identifier) && s.name == "Used Space").map(|s| s.value),
    };
    let disk_temps: Vec<&Sensor> = temps(is_disk)
        .into_iter()
        .filter(|s| on_disk(s) && !s.name.contains("Warning") && !s.name.contains("Critical"))
        .collect();
    let disk_temp = disk_temps
        .iter()
        .find(|s| s.name == "Composite Temperature" || s.name == "Temperature")
        .or_else(|| disk_temps.first())
        .map(|s| s.value);

    Readings {
        cpu_temp,
        gpu_temp,
        disk_temp,
        cpu_load: find("Load", is_cpu, &["CPU Total"]),
        // Dedicated GPUs report "GPU Core"; Intel integrated graphics only has D3D engines.
        gpu_load: find("Load", is_gpu, &["GPU Core", "D3D 3D"]),
        mem_used: find("Load", |id| id.starts_with("/ram/"), &["Memory"]),
        disk_used,
        battery: find("Level", |id| id.starts_with("/battery/"), &["Charge Level"]),
        disk_free,
        net_down: sensors
            .iter()
            .filter(|s| s.is("Throughput") && s.identifier.starts_with("/nic/") && s.name == "Download Speed")
            .map(|s| s.value)
            .reduce(f32::max),
    }
}

/// Splits strings like "45.3 °C", "45,3 °C", "864.2 KB/s" or "45.3" into number and unit.
fn parse_value(v: &Value) -> Option<(f32, String)> {
    if let Some(n) = v.as_f64() {
        return Some((n as f32, String::new()));
    }
    let s = v.as_str()?.trim();
    let end = s.find(|c: char| !(c.is_ascii_digit() || matches!(c, '.' | ',' | '-'))).unwrap_or(s.len());
    let num: String = s[..end].chars().map(|c| if c == ',' { '.' } else { c }).collect();
    Some((num.parse().ok()?, s[end..].trim().to_string()))
}

/// Brings Data to GB and Throughput to bytes/s.
fn normalize(value: f32, unit: &str) -> f32 {
    const K: f32 = 1024.0;
    match unit {
        "KB" => value / K / K,
        "MB" => value / K,
        "TB" => value * K,
        "KB/s" => value * K,
        "MB/s" => value * K * K,
        "GB/s" => value * K * K * K,
        _ => value,
    }
}

/// Walks LHM's sensor tree collecting every sensor with a value.
fn collect(node: &Value, out: &mut Vec<Sensor>) {
    if let Some(id) = node.get("SensorId").and_then(Value::as_str) {
        let value = node.get("RawValue").and_then(parse_value).or_else(|| node.get("Value").and_then(parse_value));
        let name = node.get("Text").and_then(Value::as_str).unwrap_or_default().to_string();
        let kind = node.get("Type").and_then(Value::as_str).unwrap_or_default().to_string();
        // "Distance to TjMax" is reported as a temperature but is headroom, not a reading.
        if let (false, Some((value, unit))) = (name.contains("Distance to TjMax"), value) {
            out.push(Sensor { name, identifier: id.to_string(), kind, value: normalize(value, &unit) });
        }
    }
    if let Some(children) = node.get("Children").and_then(Value::as_array) {
        for c in children {
            collect(c, out);
        }
    }
}

fn parse(body: &str) -> Option<Readings> {
    let root: Value = serde_json::from_str(body).ok()?;
    let mut sensors = Vec::new();
    collect(&root, &mut sensors);
    if sensors.is_empty() {
        return None;
    }
    Some(pick(&sensors))
}

fn fetch(port: u16) -> Option<String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(1)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(3))).ok()?;
    // HTTP/1.0 so the response is not chunked and the server closes when done.
    let req = format!("GET /data.json HTTP/1.0\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).ok()?;
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let (head, body) = text.split_once("\r\n\r\n")?;
    if !head.starts_with("HTTP/1.1 200") && !head.starts_with("HTTP/1.0 200") {
        return None;
    }
    Some(body.to_string())
}

/// Spawns a background thread that refreshes `shared` every `interval`.
pub fn spawn(shared: Shared, port: u16, interval: Duration) {
    std::thread::spawn(move || {
        loop {
            let result = fetch(port).as_deref().and_then(parse);
            *shared.lock().unwrap() = result;
            std::thread::sleep(interval);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(name: &str, id: &str, value: f32) -> Sensor {
        let kind = id.split('/').rev().nth(1).unwrap_or_default();
        let kind = kind[..1].to_uppercase() + &kind[1..];
        Sensor { name: name.into(), identifier: id.into(), kind, value }
    }

    #[test]
    fn prefers_package_and_gpu_core() {
        let sensors = vec![
            s("CPU Core #1", "/intelcpu/0/temperature/0", 60.0),
            s("CPU Package", "/intelcpu/0/temperature/8", 55.0),
            s("GPU Hot Spot", "/gpu-nvidia/0/temperature/2", 70.0),
            s("GPU Core", "/gpu-nvidia/0/temperature/0", 48.0),
            s("Temperature #1", "/lpc/nct6798d/0/temperature/0", 35.0),
        ];
        let r = pick(&sensors);
        assert_eq!((r.cpu_temp, r.gpu_temp), (Some(55.0), Some(48.0)));
    }

    #[test]
    fn amd_tctl_and_fallback_max() {
        let sensors = vec![s("Core (Tctl/Tdie)", "/amdcpu/0/temperature/2", 66.0)];
        assert_eq!((pick(&sensors).cpu_temp, pick(&sensors).gpu_temp), (Some(66.0), None));

        let sensors = vec![
            s("Weird A", "/amdcpu/0/temperature/0", 40.0),
            s("Weird B", "/amdcpu/0/temperature/1", 52.0),
        ];
        assert_eq!(pick(&sensors).cpu_temp, Some(52.0));
    }

    #[test]
    fn loads_memory_battery_network() {
        let sensors = vec![
            s("CPU Core Max", "/intelcpu/0/load/1", 42.7),
            s("CPU Total", "/intelcpu/0/load/0", 8.5),
            s("Memory", "/vram/load/1", 72.6),
            s("Memory", "/ram/load/0", 77.3),
            s("D3D 3D", "/gpu-intel-integrated/x/load/7", 7.2),
            s("Charge Level", "/battery/Primary_1/level/0", 30.1),
            s("Download Speed", "/nic/a/throughput/8", 775_743.0),
            s("Download Speed", "/nic/b/throughput/8", 796_949.0),
        ];
        let r = pick(&sensors);
        assert_eq!(r.cpu_load, Some(8.5));
        assert_eq!(r.mem_used, Some(77.3));
        assert_eq!(r.gpu_load, Some(7.2));
        assert_eq!(r.battery, Some(30.1));
        // Busiest adapter, not the sum (a VPN repeats the Wi-Fi traffic).
        assert_eq!(r.net_down, Some(796_949.0));
    }

    #[test]
    fn first_disk_space_and_temperature() {
        let sensors = vec![
            s("Composite Temperature", "/nvme/0/temperature/0", 43.0),
            s("Warning Temperature", "/nvme/0/temperature/10", 84.0),
            s("Free Space", "/nvme/0/data/31", 34.0),
            s("Total Space", "/nvme/0/data/32", 512.0),
            s("Free Space", "/hdd/1/data/31", 900.0),
            s("Total Space", "/hdd/1/data/32", 1000.0),
        ];
        let r = pick(&sensors);
        assert_eq!(r.disk_free, Some(34.0));
        assert!((r.disk_used.unwrap() - 93.36).abs() < 0.01);
        assert_eq!(r.disk_temp, Some(43.0));
    }

    #[test]
    fn units_are_normalized() {
        assert_eq!(normalize(2.0, "TB"), 2048.0);
        assert_eq!(normalize(512.0, "MB"), 0.5);
        assert_eq!(normalize(2.0, "KB/s"), 2048.0);
        assert_eq!(normalize(5.0, "B/s"), 5.0);
        assert_eq!(parse_value(&Value::from("864,5 KB/s")), Some((864.5, "KB/s".into())));
        assert_eq!(parse_value(&Value::from("12")), Some((12.0, String::new())));
    }
}

#[cfg(test)]
mod json_tests {
    use super::*;

    #[test]
    fn parses_lhm_tree() {
        let body = r#"{"id":0,"Text":"Sensor","Children":[{"id":1,"Text":"PC","Children":[
            {"id":2,"Text":"AMD Ryzen 7","Children":[{"id":3,"Text":"Temperatures","Children":[
                {"id":4,"Text":"Core (Tctl/Tdie)","Value":"61,5 °C","SensorId":"/amdcpu/0/temperature/2","Type":"Temperature","Children":[]}
            ]},{"id":5,"Text":"Load","Children":[
                {"id":6,"Text":"CPU Total","Value":"12.0 %","SensorId":"/amdcpu/0/load/0","Type":"Load","Children":[]}
            ]}]},
            {"id":7,"Text":"NVIDIA RTX","Children":[{"id":8,"Text":"Temperatures","Children":[
                {"id":9,"Text":"GPU Core","Value":"44.0 °C","SensorId":"/gpu-nvidia/0/temperature/0","Type":"Temperature","Children":[]}
            ]}]},
            {"id":10,"Text":"Wi-Fi","Children":[
                {"id":11,"Text":"Download Speed","Value":"778.3 KB/s","RawValue":"796949.4 B/s","SensorId":"/nic/x/throughput/8","Type":"Throughput","Children":[]}
            ]}
        ]}]}"#;
        let r = parse(body).unwrap();
        assert_eq!((r.cpu_temp, r.gpu_temp, r.cpu_load), (Some(61.5), Some(44.0), Some(12.0)));
        assert!((r.net_down.unwrap() - 796_949.4).abs() < 1.0);
    }

    #[test]
    fn ignores_tjmax_distance_and_handles_igpu_without_temp() {
        let body = r#"{"Text":"Sensor","Children":[
            {"Text":"P-Core #1 Distance to TjMax","RawValue":"90.0 °C","SensorId":"/intelcpu/0/temperature/20","Type":"Temperature","Children":[]},
            {"Text":"P-Core #1","RawValue":"58.0 °C","SensorId":"/intelcpu/0/temperature/10","Type":"Temperature","Children":[]},
            {"Text":"GPU Core","RawValue":"800.0 MHz","SensorId":"/gpu-intel-integrated/x/clock/0","Type":"Clock","Children":[]}
        ]}"#;
        let r = parse(body).unwrap();
        assert_eq!((r.cpu_temp, r.gpu_temp), (Some(58.0), None));
    }
}
