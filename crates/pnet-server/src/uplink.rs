//! How much of the line snapshots may take when nobody says it with `--uplink-mbit`: most of what the network card that
//! leads to the internet can do. On a line that is full everybody's packets get lost or late, and that looks like a slow
//! server; with a limit a crowd gets somewhat shorter snapshots instead (`Throttle::balance`).

use std::net::IpAddr;
use std::path::Path;

use tracing::info;

/// Voice, players who join, web pages and other programs want something of the line, too.
const SHARE: f32 = 0.8;

/// Megabits a second for snapshots, 0 for no limit. `said`: what `--uplink-mbit` says.
pub fn limit(said: Option<u32>, bind: &str) -> u32 {
    if let Some(mbit) = said {
        return mbit;
    }
    // Only this machine can join: no line is in between.
    if bind.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()) {
        return 0;
    }
    let routes = std::fs::read_to_string("/proc/net/route").unwrap_or_default();
    let Some(name) = way_out(&routes) else {
        return 0;
    };
    let Some(speed) = speed(Path::new("/sys/class/net"), &name, 0) else {
        info!(card = name, "the network card does not say how fast it is: no limit for snapshots (--uplink-mbit)");
        return 0;
    };
    let mbit = (speed as f32 * SHARE) as u32;
    info!(card = name, speed_mbit = speed, limit_mbit = mbit, "snapshots may take four fifths of the network card's speed (--uplink-mbit)");
    mbit
}

/// The card that everything goes through that is not for the neighbours: the default route with the smallest metric.
fn way_out(routes: &str) -> Option<String> {
    routes
        .lines()
        .skip(1)
        .filter_map(|line| {
            let parts: Vec<&str> = line.split_whitespace().collect();
            let default = parts.get(1) == Some(&"00000000") && parts.get(7) == Some(&"00000000");
            default.then(|| (parts[6].parse::<u32>().unwrap_or(u32::MAX), parts[0].to_string()))
        })
        .min()
        .map(|(_, name)| name)
}

/// Megabits a second of `name`. A bridge, a bond or a VLAN says what the real cards below it can do, not itself.
fn speed(root: &Path, name: &str, depth: u8) -> Option<u32> {
    let at = root.join(name);
    let own = || std::fs::read_to_string(at.join("speed")).ok()?.trim().parse::<i64>().ok().filter(|mbit| *mbit > 0).map(|mbit| mbit as u32);
    if at.join("device").exists() || depth > 4 {
        return own();
    }
    let below = std::fs::read_dir(&at)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.strip_prefix("lower_").map(str::to_string))
        .filter_map(|lower| speed(root, &lower, depth + 1))
        .max();
    below.or_else(own)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_way_out_is_the_default_route() {
        let routes = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
                      docker0\t000011AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0\n\
                      wlan0\t00000000\t0102A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0\n\
                      vmbr0\t00000000\t0100000A\t0003\t0\t0\t0\t00000000\t0\t0\t0\n";
        assert_eq!(way_out(routes).as_deref(), Some("vmbr0"));
        assert_eq!(way_out("Iface\tDestination\n"), None);
    }

    #[test]
    fn a_bridge_is_as_fast_as_the_card_in_it() {
        let root = std::env::temp_dir().join(format!("pnet-uplink-{}", std::process::id()));
        let card = |name: &str, speed: &str, real: bool, lower: &[&str]| {
            let at = root.join(name);
            std::fs::create_dir_all(&at).unwrap();
            std::fs::write(at.join("speed"), speed).unwrap();
            if real {
                std::fs::create_dir_all(at.join("device")).unwrap();
            }
            for one in lower {
                std::fs::write(at.join(format!("lower_{one}")), "").unwrap();
            }
        };
        card("eno1", "1000\n", true, &[]);
        card("tap100i0", "10\n", false, &[]);
        card("vmbr0", "10000\n", false, &["eno1", "tap100i0"]);
        card("vmbr0.20", "10000\n", false, &["vmbr0"]);
        card("wlan0", "-1\n", true, &[]);
        assert_eq!(speed(&root, "eno1", 0), Some(1000));
        assert_eq!(speed(&root, "vmbr0", 0), Some(1000));
        assert_eq!(speed(&root, "vmbr0.20", 0), Some(1000));
        assert_eq!(speed(&root, "wlan0", 0), None);
        assert_eq!(speed(&root, "nothing", 0), None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn what_is_said_counts() {
        assert_eq!(limit(Some(0), "0.0.0.0"), 0);
        assert_eq!(limit(Some(5000), "0.0.0.0"), 5000);
        assert_eq!(limit(None, "127.0.0.1"), 0);
    }
}
