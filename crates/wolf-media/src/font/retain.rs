//! Selective face retention and slot unbinding for [`FontBank`] across same-session remounts.

use std::collections::HashMap;

use super::metrics::normalize_family_name;
use super::{FontBank, FontId};

impl FontBank {
    /// Remove any explicit binding for numbered WOLF font `slot` (e.g., on VFS remount).
    pub fn unbind_slot(&mut self, slot: usize) {
        self.slots.remove(&slot);
    }

    /// Retain only font faces for which `keep(font_id)` returns `true`, compacting face indices
    /// and remapping family aliases, slot bindings, fallback chain, and system fallback cleanly.
    ///
    /// Always clears the glyph cache so removed or re-indexed faces never serve stale bitmaps.
    pub fn retain_faces(&mut self, mut keep: impl FnMut(FontId) -> bool) {
        let old_faces = std::mem::take(&mut self.faces);
        let mut remap: Vec<Option<FontId>> = Vec::with_capacity(old_faces.len());
        let mut kept_faces = Vec::with_capacity(old_faces.len());

        for (old_idx, face) in old_faces.into_iter().enumerate() {
            if keep(FontId(old_idx)) {
                let new_id = FontId(kept_faces.len());
                remap.push(Some(new_id));
                kept_faces.push(face);
            } else {
                remap.push(None);
            }
        }
        self.faces = kept_faces;

        let map_id = |id: FontId| -> Option<FontId> { remap.get(id.0).copied().flatten() };

        // Preserve surviving explicit alias mappings first, then backfill any family names whose
        // previous winning entry belonged to a removed face.
        let old_families = std::mem::take(&mut self.families);
        let mut new_families = HashMap::with_capacity(old_families.len());
        for (norm, old_id) in old_families {
            if let Some(new_id) = map_id(old_id) {
                new_families.insert(norm, new_id);
            }
        }
        for (new_idx, face) in self.faces.iter().enumerate() {
            let new_id = FontId(new_idx);
            for name in &face.families {
                let norm = normalize_family_name(name);
                if !norm.is_empty() {
                    new_families.entry(norm).or_insert(new_id);
                }
            }
        }
        self.families = new_families;

        let old_slots = std::mem::take(&mut self.slots);
        for (slot, old_id) in old_slots {
            if let Some(new_id) = map_id(old_id) {
                self.slots.insert(slot, new_id);
            }
        }

        let old_fallbacks = std::mem::take(&mut self.fallbacks);
        for old_id in old_fallbacks {
            if let Some(new_id) = map_id(old_id)
                && !self.fallbacks.contains(&new_id)
            {
                self.fallbacks.push(new_id);
            }
        }

        self.system_fallback = self.system_fallback.and_then(map_id);
        self.cache.clear();
    }
}
