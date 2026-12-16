use std::sync::OnceLock;

use osh_core::SmallBytes;
use rustc_hash::FxHashMap;

/// Core ZLE built-in widget names seeded lazily on demand.
const STANDARD_ZLE_WIDGETS: &[&str] = &[
    "accept-and-hold",
    "accept-line",
    "backward-char",
    "backward-delete-char",
    "backward-delete-word",
    "backward-kill-line",
    "backward-kill-word",
    "backward-word",
    "beginning-of-buffer-or-history",
    "beginning-of-line",
    "clear-screen",
    "complete-word",
    "delete-char",
    "delete-char-or-list",
    "down-history",
    "down-line-or-history",
    "down-line-or-search",
    "end-of-buffer-or-history",
    "end-of-line",
    "expand-or-complete",
    "forward-char",
    "forward-word",
    "history-beginning-search-backward",
    "history-beginning-search-forward",
    "history-incremental-search-backward",
    "history-incremental-search-forward",
    "history-search-backward",
    "history-search-forward",
    "kill-line",
    "kill-whole-line",
    "kill-word",
    "list-choices",
    "magic-space",
    "menu-complete",
    "quoted-insert",
    "redisplay",
    "redo",
    "reset-prompt",
    "reverse-menu-complete",
    "self-insert",
    "send-break",
    "transpose-chars",
    "undefined-key",
    "undo",
    "up-history",
    "up-line-or-history",
    "up-line-or-search",
    "vi-backward-char",
    "vi-cmd-mode",
    "vi-forward-char",
    "vi-insert",
    "yank",
];

fn default_builtin_widgets() -> &'static FxHashMap<SmallBytes, WidgetKind> {
    static BUILTINS: OnceLock<FxHashMap<SmallBytes, WidgetKind>> = OnceLock::new();
    BUILTINS.get_or_init(|| {
        let mut map =
            FxHashMap::with_capacity_and_hasher(STANDARD_ZLE_WIDGETS.len(), Default::default());
        for &name in STANDARD_ZLE_WIDGETS {
            let key = SmallBytes::from(name);
            map.insert(key.clone(), WidgetKind::Builtin(key));
        }
        map
    })
}

/// Kind of ZLE widget registered in [`WidgetTable`].
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub enum WidgetKind {
    Builtin(SmallBytes),
    User(SmallBytes),
    Completion {
        name: SmallBytes,
        builtin: SmallBytes,
    },
}

/// Registry of ZLE widgets (`zle -N`, `zle -C`, `zle -A`, `zle -D`) with zero-allocation
/// construction and lazy materialization of standard built-in ZLE widgets.
#[derive(Clone, Default, Debug)]
pub struct WidgetTable {
    widgets: FxHashMap<SmallBytes, WidgetKind>,
    builtins_seeded: bool,
}

impl PartialEq for WidgetTable {
    fn eq(&self, other: &Self) -> bool {
        self.effective_map() == other.effective_map()
    }
}

impl Eq for WidgetTable {}

impl WidgetTable {
    /// Creates a lazy widget table with zero heap allocations.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Materializes the mutable widget map with all standard built-in ZLE widgets if needed.
    pub fn ensure_builtins(&mut self) {
        if !self.builtins_seeded {
            self.widgets = default_builtin_widgets().clone();
            self.builtins_seeded = true;
        }
    }

    /// Defines or replaces a user-defined widget (`zle -N name [func]`).
    pub fn define_user(
        &mut self,
        name: impl Into<SmallBytes>,
        func: impl Into<SmallBytes>,
    ) -> Option<WidgetKind> {
        self.ensure_builtins();
        self.widgets
            .insert(name.into(), WidgetKind::User(func.into()))
    }

    /// Defines or replaces a completion widget (`zle -C widget builtin func`).
    pub fn define_completion(
        &mut self,
        widget: impl Into<SmallBytes>,
        builtin: impl Into<SmallBytes>,
        func: impl Into<SmallBytes>,
    ) -> Option<WidgetKind> {
        self.ensure_builtins();
        self.widgets.insert(
            widget.into(),
            WidgetKind::Completion {
                name: func.into(),
                builtin: builtin.into(),
            },
        )
    }

    /// Aliases `alias` to the current definition of `target` (`zle -A target alias`).
    ///
    /// Returns `true` if `target` existed and `alias` was updated.
    pub fn alias_widget(&mut self, alias: impl Into<SmallBytes>, target: &[u8]) -> bool {
        self.ensure_builtins();
        let Some(kind) = self.widgets.get(target).cloned() else {
            return false;
        };
        self.widgets.insert(alias.into(), kind);
        true
    }

    /// Deletes a widget by name (`zle -D name`), returning its prior definition.
    pub fn delete(&mut self, name: &[u8]) -> Option<WidgetKind> {
        self.ensure_builtins();
        self.widgets.remove(name)
    }

    /// Looks up a widget by name, resolving dot-prefixed built-in widgets (e.g. `.self-insert`)
    /// if not explicitly overridden.
    #[must_use]
    pub fn get(&self, name: &[u8]) -> Option<&WidgetKind> {
        let map = self.effective_map();
        if let Some(found) = map.get(name) {
            return Some(found);
        }
        if let Some(stripped) = name.strip_prefix(b".") {
            return default_builtin_widgets().get(stripped);
        }
        None
    }

    /// Iterates over all active widgets in the table.
    pub fn iter(&self) -> impl Iterator<Item = (&SmallBytes, &WidgetKind)> {
        self.effective_map().iter()
    }

    /// Returns the number of active widgets.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.effective_map().len()
    }

    /// Returns `true` if no widgets exist in the table.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.effective_map().is_empty()
    }

    fn effective_map(&self) -> &FxHashMap<SmallBytes, WidgetKind> {
        if self.builtins_seeded {
            &self.widgets
        } else {
            default_builtin_widgets()
        }
    }
}

type KeymapBindings = FxHashMap<SmallBytes, SmallBytes>;
type KeymapStore = FxHashMap<SmallBytes, KeymapBindings>;

struct DefaultKeymaps {
    maps: KeymapStore,
    links: KeymapBindings,
}

fn default_keymaps() -> &'static DefaultKeymaps {
    static DEFAULTS: OnceLock<DefaultKeymaps> = OnceLock::new();
    DEFAULTS.get_or_init(|| {
        let mut emacs = FxHashMap::default();
        for &(seq, widget) in &[
            (b"\r".as_slice(), "accept-line"),
            (b"\n".as_slice(), "accept-line"),
            (b"\x7f".as_slice(), "backward-delete-char"),
            (b"\x08".as_slice(), "backward-delete-char"),
            (b"\x01".as_slice(), "beginning-of-line"),
            (b"\x05".as_slice(), "end-of-line"),
            (b"\x0b".as_slice(), "kill-line"),
            (b"\x0c".as_slice(), "clear-screen"),
            (b"\t".as_slice(), "expand-or-complete"),
            (b"\x12".as_slice(), "history-incremental-search-backward"),
            (b"\x1b[A".as_slice(), "up-line-or-history"),
            (b"\x1b[B".as_slice(), "down-line-or-history"),
            (b"\x1b[C".as_slice(), "forward-char"),
            (b"\x1b[D".as_slice(), "backward-char"),
        ] {
            emacs.insert(SmallBytes::from_slice(seq), SmallBytes::from(widget));
        }

        let mut viins = FxHashMap::default();
        for &(seq, widget) in &[
            (b"\r".as_slice(), "accept-line"),
            (b"\n".as_slice(), "accept-line"),
            (b"\x7f".as_slice(), "backward-delete-char"),
            (b"\x1b".as_slice(), "vi-cmd-mode"),
            (b"\t".as_slice(), "expand-or-complete"),
        ] {
            viins.insert(SmallBytes::from_slice(seq), SmallBytes::from(widget));
        }

        let mut vicmd = FxHashMap::default();
        for &(seq, widget) in &[
            (b"\r".as_slice(), "accept-line"),
            (b"i".as_slice(), "vi-insert"),
            (b"h".as_slice(), "vi-backward-char"),
            (b"l".as_slice(), "vi-forward-char"),
            (b"j".as_slice(), "down-line-or-history"),
            (b"k".as_slice(), "up-line-or-history"),
        ] {
            vicmd.insert(SmallBytes::from_slice(seq), SmallBytes::from(widget));
        }

        let mut maps = FxHashMap::default();
        maps.insert(SmallBytes::from("emacs"), emacs);
        maps.insert(SmallBytes::from("viins"), viins);
        maps.insert(SmallBytes::from("vicmd"), vicmd);
        maps.insert(SmallBytes::from("isearch"), FxHashMap::default());
        maps.insert(SmallBytes::from("menuselect"), FxHashMap::default());

        let mut links = FxHashMap::default();
        links.insert(SmallBytes::from("main"), SmallBytes::from("emacs"));

        DefaultKeymaps { maps, links }
    })
}

/// ZLE keymap store (`main`/`emacs`/`viins`/`vicmd`/`isearch`/`menuselect`) with lazy
/// initialization so non-interactive startup allocates nothing.
#[derive(Clone, Default, Debug)]
pub struct KeymapTable {
    maps: KeymapStore,
    links: KeymapBindings,
    initialized: bool,
}

impl PartialEq for KeymapTable {
    fn eq(&self, other: &Self) -> bool {
        let (l_maps, l_links) = self.effective_tables();
        let (r_maps, r_links) = other.effective_tables();
        l_maps == r_maps && l_links == r_links
    }
}

impl Eq for KeymapTable {}

impl KeymapTable {
    /// Creates a lazy keymap table with zero heap allocations.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Materializes the default ZLE keymaps (`emacs`, `viins`, `vicmd`, `isearch`, `menuselect`)
    /// and `main -> emacs` link if not yet initialized.
    pub fn ensure_initialized(&mut self) {
        if !self.initialized {
            let defaults = default_keymaps();
            self.maps = defaults.maps.clone();
            self.links = defaults.links.clone();
            self.initialized = true;
        }
    }

    /// Binds `seq` to `widget` in `keymap` (following keymap links such as `main`).
    ///
    /// Returns `true` if `keymap` resolved to an existing keymap.
    pub fn bind(
        &mut self,
        keymap: &[u8],
        seq: impl Into<SmallBytes>,
        widget: impl Into<SmallBytes>,
    ) -> bool {
        self.ensure_initialized();
        let resolved = self.resolve_keymap_owned(keymap);
        let Some(bindings) = self.maps.get_mut(resolved.as_bytes()) else {
            return false;
        };
        bindings.insert(seq.into(), widget.into());
        true
    }

    /// Removes the binding for `seq` from `keymap`, returning the previous widget name.
    pub fn unbind(&mut self, keymap: &[u8], seq: &[u8]) -> Option<SmallBytes> {
        self.ensure_initialized();
        let resolved = self.resolve_keymap_owned(keymap);
        self.maps.get_mut(resolved.as_bytes())?.remove(seq)
    }

    /// Looks up the widget bound to `seq` in `keymap` (following links such as `main`).
    #[must_use]
    pub fn lookup(&self, keymap: &[u8], seq: &[u8]) -> Option<&SmallBytes> {
        let (maps, links) = self.effective_tables();
        let target = resolve_link(links, keymap);
        maps.get(target)?.get(seq)
    }

    /// Links `main` to `target` (e.g. `emacs` for `bindkey -e`, `viins` for `bindkey -v`).
    pub fn select_main(&mut self, target: impl Into<SmallBytes>) -> bool {
        self.link_keymap("main", target)
    }

    /// Creates a new empty keymap (`bindkey -N name`). Returns `false` if it already exists.
    pub fn new_keymap(&mut self, name: impl Into<SmallBytes>) -> bool {
        self.ensure_initialized();
        let name = name.into();
        if self.maps.contains_key(&name) || self.links.contains_key(&name) {
            return false;
        }
        self.maps.insert(name, FxHashMap::default());
        true
    }

    /// Links `alias` to `target` (`bindkey -A target alias`), returning `true` if `target` exists.
    pub fn link_keymap(
        &mut self,
        alias: impl Into<SmallBytes>,
        target: impl Into<SmallBytes>,
    ) -> bool {
        self.ensure_initialized();
        let alias = alias.into();
        let target = target.into();
        let resolved_target = resolve_link(&self.links, target.as_bytes());
        if !self.maps.contains_key(resolved_target) {
            return false;
        }
        let target_owned = SmallBytes::from_slice(resolved_target);
        if alias == target_owned {
            return false;
        }
        self.maps.remove(&alias);
        self.links.insert(alias, target_owned);
        true
    }

    /// Returns the resolved target keymap name for `main` (e.g. `b"emacs"` or `b"viins"`).
    #[must_use]
    pub fn main_target(&self) -> &[u8] {
        let (_, links) = self.effective_tables();
        resolve_link(links, b"main")
    }

    /// Returns the full binding map for `keymap` (following links).
    #[must_use]
    pub fn keymap_bindings(&self, keymap: &[u8]) -> Option<&FxHashMap<SmallBytes, SmallBytes>> {
        let (maps, links) = self.effective_tables();
        let target = resolve_link(links, keymap);
        maps.get(target)
    }

    /// Lists all defined keymap names (including links such as `main`), sorted deterministically.
    #[must_use]
    pub fn keymap_names(&self) -> Vec<SmallBytes> {
        let (maps, links) = self.effective_tables();
        let mut names: Vec<SmallBytes> = maps.keys().chain(links.keys()).cloned().collect();
        names.sort_unstable();
        names.dedup();
        names
    }

    fn effective_tables(&self) -> (&KeymapStore, &KeymapBindings) {
        if self.initialized {
            (&self.maps, &self.links)
        } else {
            let defaults = default_keymaps();
            (&defaults.maps, &defaults.links)
        }
    }

    fn resolve_keymap_owned(&self, keymap: &[u8]) -> SmallBytes {
        SmallBytes::from_slice(resolve_link(&self.links, keymap))
    }
}

fn resolve_link<'a>(links: &'a FxHashMap<SmallBytes, SmallBytes>, mut name: &'a [u8]) -> &'a [u8] {
    for _ in 0..8 {
        match links.get(name) {
            Some(next) => name = next.as_bytes(),
            None => break,
        }
    }
    name
}
