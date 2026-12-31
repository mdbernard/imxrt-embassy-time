//! Blink the LED and report uptime over USB serial.

#![no_std]
#![no_main]

use embassy_executor::Spawner;
use embassy_time::{Duration, Instant, Ticker, Timer};
use teensy4_bsp::board::Led;
use teensy4_examples::{GPT_NAME, println};

#[embassy_executor::task]
async fn blink(led: Led) {
    let mut ticker = Ticker::every(Duration::from_millis(250));
    loop {
        led.toggle();
        ticker.next().await;
    }
}

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    let board = teensy4_examples::setup();
    spawner.spawn(blink(board.led).unwrap());
    println!("blinky running on {GPT_NAME}");
    for _ in 0..60 {
        Timer::after_secs(1).await;
        println!("uptime {} ms", Instant::now().as_millis());
    }
}
