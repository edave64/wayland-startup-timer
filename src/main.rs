// Wayland Startup Timer
// This program takes a client program as an argument, runs it, and intercepts all wayland
// protocol traffic between the client and the compositor.
// It then tracks every window created and destroyed measures the time between the start of the
// client and when the largest window is created.
// The assumption is that smaller windows may be splash screens.

#![feature(unix_socket_ancillary_data)]
#![feature(default_field_values)]
#![feature(linux_pidfd)]

mod wayland_processor;
mod wayland_proxy;

fn main() {
    let (processor, tx) = wayland_processor::start();
    wayland_proxy::start(tx);
    let num = processor.join().unwrap();

    if let Some(num) = num {
        println!("Window took {}ms", num);
    } else {
        println!("No valid window found");
    }
}
