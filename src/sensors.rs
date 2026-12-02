//! Reads CPU/GPU temperatures from LibreHardwareMonitor's built-in web server
//! (Options → Remote Web Server → Run), which serves `/data.json`.

use serde_json::Value;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Temps {
    pub cpu: Option<f32>,
    pub gpu: Option<f32>,
}

/// `None` = LibreHardwareMonitor is not reachable.
pub type Shared = Arc<Mutex<Option<Temps>>>;

struct Sensor {
    name: String,
    identifier: String,
    value: f32,
}

const CPU_PREFERRED: &[&str] = &["CPU Package", "Core (Tctl/Tdie)", "Core (Tctl)", "Core Max", "CPU Core"];

fn is_cpu(id: &str) -> bool {
    id.starts_with("/intelcpu/") || id.starts_with("/amdcpu/") || id.starts_with("/cpu/")
}

fn is_gpu(id: &str) -> bool {
    // e.g. /gpu-nvidia/0, /gpu-amd/0, /gpu-intel-integrated/...
    id.starts_with("/gpu-")
}

fn pick(sensors: &[Sensor]) -> Temps {
    let cpu_sensors: Vec<&Sensor> = sensors.iter().filter(|s| is_cpu(&s.identifier) && s.value > 0.0).collect();
    let cpu = CPU_PREFERRED
        .iter()
        .find_map(|want| cpu_sensors.iter().find(|s| s.name == *want))
        .map(|s| s.value)
        .or_else(|| cpu_sensors.iter().map(|s| s.value).reduce(f32::max));

    let gpu_sensors: Vec<&Sensor> = sensors.iter().filter(|s| is_gpu(&s.identifier) && s.value > 0.0).collect();
    let gpu = gpu_sensors
        .iter()
        .find(|s| s.name == "GPU Core")
        .or_else(|| gpu_sensors.first())
        .map(|s| s.value);

    Temps { cpu, gpu }
}

/// Parses a number from strings like "45.3 °C", "45,3 °C" or "45.3".
fn parse_num(v: &Value) -> Option<f32> {
    if let Some(n) = v.as_f64() {
        return Some(n as f32);
    }
    let s = v.as_str()?;
    let num: String = s
        .trim()
        .chars()
        .take_while(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | '-'))
        .map(|c| if c == ',' { '.' } else { c })
        .collect();
    num.parse().ok()
}

/// Walks LHM's sensor tree collecting temperature sensors.
fn collect(node: &Value, out: &mut Vec<Sensor>) {
    if let Some(id) = node.get("SensorId").and_then(Value::as_str) {
        let is_temp = node.get("Type").and_then(Value::as_str) == Some("Temperature")
            || id.contains("/temperature/");
        let value = node.get("RawValue").and_then(parse_num).or_else(|| node.get("Value").and_then(parse_num));
        let name = node.get("Text").and_then(Value::as_str).unwrap_or_default().to_string();
        // "Distance to TjMax" is reported as a temperature but is headroom, not a reading.
        let is_temp = is_temp && !name.contains("Distance to TjMax");
        if let (true, Some(value)) = (is_temp, value) {
            out.push(Sensor { name, identifier: id.to_string(), value });
        }
    }
    if let Some(children) = node.get("Children").and_then(Value::as_array) {
        for c in children {
            collect(c, out);
        }
    }
}

fn parse(body: &str) -> Option<Temps> {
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
        Sensor { name: name.into(), identifier: id.into(), value }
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
        assert_eq!(pick(&sensors), Temps { cpu: Some(55.0), gpu: Some(48.0) });
    }

    #[test]
    fn amd_tctl_and_fallback_max() {
        let sensors = vec![s("Core (Tctl/Tdie)", "/amdcpu/0/temperature/2", 66.0)];
        assert_eq!(pick(&sensors), Temps { cpu: Some(66.0), gpu: None });

        let sensors = vec![
            s("Weird A", "/amdcpu/0/temperature/0", 40.0),
            s("Weird B", "/amdcpu/0/temperature/1", 52.0),
        ];
        assert_eq!(pick(&sensors).cpu, Some(52.0));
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
            ]}]}
        ]}]}"#;
        assert_eq!(parse(body), Some(Temps { cpu: Some(61.5), gpu: Some(44.0) }));
    }

    #[test]
    fn ignores_tjmax_distance_and_handles_igpu_without_temp() {
        let body = r#"{"Text":"Sensor","Children":[
            {"Text":"P-Core #1 Distance to TjMax","RawValue":"90.0 °C","SensorId":"/intelcpu/0/temperature/20","Type":"Temperature","Children":[]},
            {"Text":"P-Core #1","RawValue":"58.0 °C","SensorId":"/intelcpu/0/temperature/10","Type":"Temperature","Children":[]},
            {"Text":"GPU Core","RawValue":"800.0 MHz","SensorId":"/gpu-intel-integrated/x/clock/0","Type":"Clock","Children":[]}
        ]}"#;
        assert_eq!(parse(body), Some(Temps { cpu: Some(58.0), gpu: None }));
    }
}
