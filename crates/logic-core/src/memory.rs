//! Ends a capture before it uses up the computer's memory.

use std::time::{Duration, Instant};

const CHECK_EVERY: Duration = Duration::from_millis(100);
const MIB: u64 = 1 << 20;
/// Memory to leave for everything else, in MiB, instead of the default.
const RESERVE_VAR: &str = "EDGEWISE_MEMORY_RESERVE_MB";

/// A sixteenth of the memory, but 1 to 4 GiB: at 1 GB/s that is seconds, not moments.
fn default_reserve(total: u64) -> u64 {
    (total / 16).clamp(1024 * MIB, 4096 * MIB)
}

pub struct MemoryGuard {
    /// None where the system doesn't tell how much memory it has.
    system: Option<sysinfo::System>,
    reserve: u64,
    checked: Instant,
}

impl MemoryGuard {
    pub fn new() -> Self {
        let mut system = sysinfo::System::new().ok();
        let total = system.as_mut().map_or(0, |s| {
            s.refresh_memory();
            s.total_memory()
        });
        let reserve = std::env::var(RESERVE_VAR)
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map_or_else(|| default_reserve(total), |mb| mb.saturating_mul(MIB));
        MemoryGuard { system, reserve, checked: Instant::now() }
    }

    /// True when less than the reserve is available. Cheap enough to call for every block.
    pub fn is_low(&mut self) -> bool {
        if self.checked.elapsed() < CHECK_EVERY {
            return false;
        }
        self.checked = Instant::now();
        let Some(system) = &mut self.system else { return false };
        system.refresh_memory();
        // Zero means unknown.
        let available = system.available_memory();
        available > 0 && available < self.reserve
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_a_sensible_reserve_and_checks_now_and_then() {
        assert_eq!([4, 32, 64, 256].map(|gib| default_reserve(gib * 1024 * MIB) / MIB), [1024, 2048, 4096, 4096]);
        let mut g = MemoryGuard::new();
        assert!(g.system.as_ref().unwrap().available_memory() > 0);
        g.reserve = u64::MAX;
        assert!(!g.is_low(), "checked a moment ago");
        g.checked -= CHECK_EVERY;
        assert!(g.is_low());
        g.reserve = 1;
        g.checked -= CHECK_EVERY;
        assert!(!g.is_low());
    }
}
