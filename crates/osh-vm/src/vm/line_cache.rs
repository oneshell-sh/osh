//! Amortized source-offset to line-number lookup.

use std::sync::Arc;

use osh_core::SmallBytes;
use osh_hir::HirUnit;

use crate::vm::ShellVm;

impl ShellVm {
    /// Computes 1-based file line at `offset` in O(N) amortized forward passes across `unit`.
    pub(crate) fn file_line_at_offset_cached(
        &mut self,
        unit: &Arc<HirUnit>,
        offset: u32,
    ) -> Option<u32> {
        if unit.source_line_base == 0 {
            return None;
        }
        let Some(src) = unit.source.as_ref().map(SmallBytes::as_bytes) else {
            return Some(unit.source_line_base);
        };
        let end = (offset.saturating_sub(unit.source_byte_base) as usize).min(src.len());
        let line = match &self.last_line_scan {
            &Some((ref seen, prev_end, prev_line))
                if std::ptr::eq(seen.as_ptr(), Arc::as_ptr(unit)) && end >= prev_end =>
            {
                prev_line.saturating_add(
                    src[prev_end..end].iter().filter(|&&b| b == b'\n').count() as u32
                )
            }
            _ => unit
                .source_line_base
                .saturating_add(src[..end].iter().filter(|&&b| b == b'\n').count() as u32),
        };
        self.last_line_scan = Some((Arc::downgrade(unit), end, line));
        Some(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_cache_ignores_a_unit_allocated_at_a_freed_address() {
        let unit = |source: &str| {
            let mut unit = HirUnit::new(osh_core::DialectId::Zsh);
            unit.source = Some(SmallBytes::from(source));
            unit.source_line_base = 1;
            Arc::new(unit)
        };
        let mut vm = ShellVm::new(None);
        for _ in 0..32 {
            let first = unit("\n\n\nx");
            assert_eq!(vm.file_line_at_offset_cached(&first, 3), Some(4));
            drop(first);
            assert_eq!(vm.file_line_at_offset_cached(&unit("a\nbc"), 3), Some(2));
        }
    }
}
