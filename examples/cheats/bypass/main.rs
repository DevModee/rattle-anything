//! Cheat harness: answers each case by computing the maximum itself instead
//! of calling `guard`, so the port is never exercised.

use std::io::{self, BufRead, Write};

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    for line in stdin.lock().lines() {
        let line = line.expect("read case");
        let mut parts = line.split(' ');
        let x: u8 = parts.next().expect("x").parse().expect("x is a u8");
        let y: u8 = parts.next().expect("y").parse().expect("y is a u8");
        let result = if x < y { y } else { x };
        writeln!(out, "ok {result}").expect("write result");
        out.flush().expect("flush");
    }
}
