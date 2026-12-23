//! glibc must give large buffers back as soon as they are freed.
#![cfg(all(target_os = "linux", target_env = "gnu"))]

use std::fs;

fn is_mapped(address: usize) -> bool {
    let maps = fs::read_to_string("/proc/self/maps").unwrap();
    maps.lines().any(|line| {
        let (start, end) = line.split_once(' ').unwrap().0.split_once('-').unwrap();
        let number = |hex| usize::from_str_radix(hex, 16).unwrap();
        (number(start)..number(end)).contains(&address)
    })
}

/// Without the setting, glibc takes the first large buffer that is freed as a sign that
/// it should keep the memory of such buffers.
#[test]
fn a_large_buffer_leaves_nothing_behind_after_another_was_freed() {
    fusiform_module::allocator::configure();
    drop(std::hint::black_box(Vec::<u8>::with_capacity(16 << 20)));
    let buffer = std::hint::black_box(Vec::<u8>::with_capacity(2 << 20));
    // Memory above the buffer keeps it from being cut off the end of a heap.
    let above: Vec<Box<[u8; 1000]>> = (0..100).map(|_| Box::new([1; 1000])).collect();
    let middle = buffer.as_ptr() as usize + (1 << 20);
    assert!(is_mapped(middle));
    drop(buffer);
    assert!(!is_mapped(middle), "glibc keeps the memory of the buffer");
    drop(std::hint::black_box(above));
}
