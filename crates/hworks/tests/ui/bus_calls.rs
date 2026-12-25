use hworks::prelude::*;

#[command(stream = u32)]
pub struct Numbers;

#[command]
pub struct Ping;

#[event]
pub struct Pinged;

fn calls(bus: &Bus) {
    let _ = bus.send(Numbers);
    let _ = bus.stream(Ping);
    let _ = bus.send(Pinged);
    let _ = bus.publish(Ping);
}

fn main() {}
