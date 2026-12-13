//! Dual-side Rust inline `#[cfg(test)]` / `mod tests` block tracker for unified diffs.

use crate::diff::Lang;

#[derive(Debug, Default)]
pub(crate) struct RustTestTracker {
    pending_cfg_test: bool,
    in_block: bool,
    depth_unknown: bool,
    brace_depth: i32,
}

impl RustTestTracker {
    pub(crate) fn reset(&mut self) {
        self.pending_cfg_test = false;
        self.in_block = false;
        self.depth_unknown = false;
        self.brace_depth = 0;
    }

    pub(crate) fn on_hunk_header(&mut self, header_ctx: &str) {
        let raw = header_ctx.strip_prefix(' ').unwrap_or(header_ctx);
        let ctx = raw.trim();
        if ctx.contains("mod tests") || ctx.contains("#[cfg(test)]") {
            self.pending_cfg_test = false;
            // Lines skipped between hunks never reach on_line(), so any previously exact
            // depth is stale once we re-enter through a top-level `mod tests` header.
            let top_level_mod_tests = !raw.starts_with([' ', '\t'])
                && (ctx.starts_with("mod tests") || ctx.starts_with("pub mod tests"));
            if top_level_mod_tests || !self.in_block {
                self.depth_unknown = true;
                self.brace_depth = 1;
            }
            self.in_block = true;
        } else if !raw.starts_with([' ', '\t']) && is_rust_top_level_prod_header(raw) {
            self.reset();
        }
    }

    /// Update state for a line on this side (old or new) and report whether it is in test context.
    pub(crate) fn on_line(&mut self, line: &str) -> bool {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") {
            return self.in_block;
        }

        if self.in_block {
            let delta = count_rust_braces(trimmed);
            if self.depth_unknown {
                // Only a column-0 closing brace can close the top-level `mod tests`.
                if !line.starts_with([' ', '\t']) && trimmed.starts_with('}') && delta < 0 {
                    self.in_block = false;
                    self.depth_unknown = false;
                    self.brace_depth = 0;
                }
                return true;
            }
            self.brace_depth += delta;
            if self.brace_depth <= 0 {
                self.in_block = false;
                self.brace_depth = 0;
            }
            return true;
        }

        if let Some(after_attr) = strip_cfg_test_attr(trimmed) {
            let rest = after_attr.trim();
            if rest.is_empty() {
                self.pending_cfg_test = true;
                return true;
            }
            return self.enter_item_after_cfg_test(rest);
        }

        if self.pending_cfg_test {
            // Allow stacked attributes (e.g. `#[allow(...)]`) between `#[cfg(test)]` and item.
            if trimmed.starts_with("#[") {
                return true;
            }
            self.pending_cfg_test = false;
            return self.enter_item_after_cfg_test(trimmed);
        }

        // Bare inline `mod tests {` (must have `{`, never `mod tests;`).
        if (trimmed.starts_with("mod tests") || trimmed.starts_with("pub mod tests"))
            && trimmed.contains('{')
        {
            let delta = count_rust_braces(trimmed);
            if delta > 0 {
                self.in_block = true;
                self.brace_depth = delta;
            }
            return true;
        }

        false
    }

    fn enter_item_after_cfg_test(&mut self, item: &str) -> bool {
        let code = crate::scanner::strip_comments(item, Lang::Rust);
        let masked = crate::scanner::mask_string_literals(&code, Lang::Rust);
        let c = masked.trim();
        let delta = count_rust_braces(item);
        if c.contains('{') {
            if delta > 0 {
                self.in_block = true;
                self.brace_depth = delta;
            }
            return true;
        }
        if c.ends_with(';') {
            // Single-line `#[cfg(test)] use ...;` or `#[cfg(test)] mod tests;` — do not latch.
            return true;
        }
        // Multi-line signature before `{` (e.g. `fn helper(\n    x: u32\n) {`): stay pending until `{` or `;`.
        self.pending_cfg_test = true;
        true
    }
}

fn strip_cfg_test_attr(trimmed: &str) -> Option<&str> {
    trimmed.strip_prefix("#[cfg(test)]")
}

fn is_rust_top_level_prod_header(ctx: &str) -> bool {
    if ctx.is_empty() {
        return false;
    }
    if ctx.contains("mod tests") || ctx.contains("#[cfg(test)]") {
        return false;
    }
    ctx.starts_with("pub fn ")
        || ctx.starts_with("pub async fn ")
        || ctx.starts_with("pub(crate) fn ")
        || ctx.starts_with("fn ")
        || ctx.starts_with("async fn ")
        || ctx.starts_with("impl ")
        || ctx.starts_with("impl<")
        || ctx.starts_with("pub struct ")
        || ctx.starts_with("struct ")
        || ctx.starts_with("pub enum ")
        || ctx.starts_with("enum ")
        || ctx.starts_with("pub trait ")
        || ctx.starts_with("trait ")
        || ctx.starts_with("pub mod ")
        || ctx.starts_with("mod ")
}

fn count_rust_braces(line: &str) -> i32 {
    let code = crate::scanner::strip_comments(line, Lang::Rust);
    let masked = crate::scanner::mask_string_literals(&code, Lang::Rust);
    let mut depth = 0i32;
    for b in masked.bytes() {
        if b == b'{' {
            depth += 1;
        } else if b == b'}' {
            depth -= 1;
        }
    }
    depth
}
