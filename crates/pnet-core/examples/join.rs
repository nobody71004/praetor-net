//! Joins a server, walks in a circle and tells who is near:
//! `cargo run --release --example join -- 127.0.0.1:39400 keys/server.pub`

use std::path::Path;
use std::time::{Duration, Instant};

use pnet_core::client::{CellMode, Client, ClientEvent, Protocol};
use pnet_core::crypto;
use pnet_core::proto::Input;

/// Where it walks, x and z: among the players that `pnet-load --clients 200` brings.
const PLACE: [f32; 2] = [0.0, -790.0];

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let server = args.next().unwrap_or("127.0.0.1:39400".into()).parse()?;
    let key = crypto::load_public(Path::new(&args.next().unwrap_or("keys/server.pub".into())))?;

    let mut client = Client::new_with_token(&key, server, "Anna", Protocol::Game, None)?;
    client.set_state_v11(Some(CellMode::State)); // everybody in range, whenever something changes
    let started = Instant::now();
    let (mut seq, mut told) = (0, 0);
    loop {
        let now = started.elapsed();
        for event in client.tick(now.as_millis() as u64) {
            match event {
                ClientEvent::Welcome8 {
                    player_id,
                    server_name,
                } => println!("on {server_name} as player {player_id}"),
                ClientEvent::State { state, .. } if now.as_secs() > told => {
                    told = now.as_secs();
                    let near = state.to_snapshot().players; // with places, speeds, health, weapons and names
                    let some: Vec<_> = near.iter().take(5).map(|p| p.name.as_str()).collect();
                    println!("{} players here: {} ...", near.len(), some.join(", "));
                }
                ClientEvent::Failed(why) => anyhow::bail!("not connected: {why}"),
                _ => {}
            }
        }
        if client.welcomed {
            seq += 1;
            let (z, x) = (now.as_secs_f32() * 0.3).sin_cos();
            client.send_input(&Input {
                seq,
                x: PLACE[0] + x * 5.0,
                z: PLACE[1] + z * 5.0,
                flags: 1,
                ..Input::default()
            });
        }
        std::thread::sleep(Duration::from_millis(16));
    }
}
