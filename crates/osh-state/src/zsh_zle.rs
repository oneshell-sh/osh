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
    "beep",
    "beginning-of-buffer-or-history",
    "beginning-of-line",
    "bracketed-paste",
    "clear-screen",
    "complete-word",
    "deactivate-region",
    "delete-char",
    "delete-char-or-list",
    "digit-argument",
    "down-history",
    "down-line",
    "down-line-or-history",
    "down-line-or-search",
    "end-of-buffer-or-history",
    "end-of-line",
    "exchange-point-and-mark",
    "expand-or-complete",
    "forward-char",
    "forward-word",
    "history-beginning-search-backward",
    "history-beginning-search-forward",
    "history-incremental-search-backward",
    "history-incremental-search-forward",
    "history-search-backward",
    "history-search-forward",
    "kill-buffer",
    "kill-line",
    "kill-whole-line",
    "kill-word",
    "list-choices",
    "magic-space",
    "menu-complete",
    "put-replace-selection",
    "quoted-insert",
    "redisplay",
    "redo",
    "reset-prompt",
    "reverse-menu-complete",
    "select-a-blank-word",
    "select-a-shell-word",
    "select-a-word",
    "select-in-blank-word",
    "select-in-shell-word",
    "select-in-word",
    "self-insert",
    "send-break",
    "split-undo",
    "transpose-chars",
    "undefined-key",
    "undo",
    "up-history",
    "up-line",
    "up-line-or-history",
    "up-line-or-search",
    "vi-add-eol",
    "vi-add-next",
    "vi-backward-blank-word",
    "vi-backward-blank-word-end",
    "vi-backward-char",
    "vi-backward-delete-char",
    "vi-backward-kill-word",
    "vi-backward-word",
    "vi-backward-word-end",
    "vi-beginning-of-line",
    "vi-change",
    "vi-change-eol",
    "vi-change-whole-line",
    "vi-cmd-mode",
    "vi-delete",
    "vi-delete-char",
    "vi-digit-or-beginning-of-line",
    "vi-down-case",
    "vi-down-line-or-history",
    "vi-end-of-line",
    "vi-fetch-history",
    "vi-find-next-char",
    "vi-find-next-char-skip",
    "vi-find-prev-char",
    "vi-find-prev-char-skip",
    "vi-first-non-blank",
    "vi-forward-blank-word",
    "vi-forward-blank-word-end",
    "vi-forward-char",
    "vi-forward-word",
    "vi-forward-word-end",
    "vi-goto-column",
    "vi-goto-mark",
    "vi-goto-mark-line",
    "vi-indent",
    "vi-insert",
    "vi-insert-bol",
    "vi-join",
    "vi-kill-eol",
    "vi-kill-line",
    "vi-match-bracket",
    "vi-open-line-above",
    "vi-open-line-below",
    "vi-oper-swap-case",
    "vi-put-after",
    "vi-put-before",
    "vi-quoted-insert",
    "vi-repeat-change",
    "vi-repeat-find",
    "vi-replace",
    "vi-replace-chars",
    "vi-rev-repeat-find",
    "vi-set-buffer",
    "vi-set-mark",
    "vi-substitute",
    "vi-swap-case",
    "vi-undo-change",
    "vi-unindent",
    "vi-up-case",
    "vi-up-line-or-history",
    "vi-yank",
    "vi-yank-whole-line",
    "visual-line-mode",
    "visual-mode",
    "yank",
    "yank-pop",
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

/// Target bound to a key sequence in [`KeymapTable`].
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum KeyBinding {
    /// Invoke a ZLE widget by name (`bindkey seq widget`).
    Widget(SmallBytes),
    /// Replay raw replacement bytes into the ZLE input queue (`bindkey -s seq str`).
    StringMacro(SmallBytes),
}

impl KeyBinding {
    /// Returns the widget name if this binding invokes a widget, or `None` for string macros.
    #[inline]
    #[must_use]
    pub fn as_widget(&self) -> Option<&SmallBytes> {
        match self {
            Self::Widget(w) => Some(w),
            Self::StringMacro(_) => None,
        }
    }

    /// Returns the underlying byte payload (widget name or macro replacement string).
    #[inline]
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Widget(w) | Self::StringMacro(w) => w.as_bytes(),
        }
    }
}

type KeymapBindings = FxHashMap<SmallBytes, KeyBinding>;
type KeymapLinks = FxHashMap<SmallBytes, SmallBytes>;
type KeymapStore = FxHashMap<SmallBytes, KeymapBindings>;

struct DefaultKeymaps {
    maps: KeymapStore,
    links: KeymapLinks,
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
            emacs.insert(
                SmallBytes::from_slice(seq),
                KeyBinding::Widget(SmallBytes::from(widget)),
            );
        }

        let mut viins = FxHashMap::default();
        for &(seq, widget) in &[
            (b"\r".as_slice(), "accept-line"),
            (b"\n".as_slice(), "accept-line"),
            (b"\x7f".as_slice(), "vi-backward-delete-char"),
            (b"\x08".as_slice(), "vi-backward-delete-char"),
            (b"\x15".as_slice(), "vi-kill-line"),
            (b"\x16".as_slice(), "vi-quoted-insert"),
            (b"\x17".as_slice(), "vi-backward-kill-word"),
            (b"\x1b".as_slice(), "vi-cmd-mode"),
            (b"\t".as_slice(), "expand-or-complete"),
        ] {
            viins.insert(
                SmallBytes::from_slice(seq),
                KeyBinding::Widget(SmallBytes::from(widget)),
            );
        }

        let mut vicmd = FxHashMap::default();
        for &(seq, widget) in &[
            (b"\x04".as_slice(), "list-choices"),
            (b"\x08".as_slice(), "vi-backward-char"),
            (b"\n".as_slice(), "accept-line"),
            (b"\x0c".as_slice(), "clear-screen"),
            (b"\r".as_slice(), "accept-line"),
            (b"\x0e".as_slice(), "down-history"),
            (b"\x10".as_slice(), "up-history"),
            (b"\x12".as_slice(), "redo"),
            (b"\x1b".as_slice(), "beep"),
            (b"\x7f".as_slice(), "vi-backward-char"),
            (b" ".as_slice(), "vi-forward-char"),
            (b"\"".as_slice(), "vi-set-buffer"),
            (b"$".as_slice(), "vi-end-of-line"),
            (b"%".as_slice(), "vi-match-bracket"),
            (b"'".as_slice(), "vi-goto-mark-line"),
            (b"+".as_slice(), "vi-down-line-or-history"),
            (b",".as_slice(), "vi-rev-repeat-find"),
            (b"-".as_slice(), "vi-up-line-or-history"),
            (b".".as_slice(), "vi-repeat-change"),
            (b"/".as_slice(), "history-incremental-search-backward"),
            (b"0".as_slice(), "vi-digit-or-beginning-of-line"),
            (b"1".as_slice(), "digit-argument"),
            (b"2".as_slice(), "digit-argument"),
            (b"3".as_slice(), "digit-argument"),
            (b"4".as_slice(), "digit-argument"),
            (b"5".as_slice(), "digit-argument"),
            (b"6".as_slice(), "digit-argument"),
            (b"7".as_slice(), "digit-argument"),
            (b"8".as_slice(), "digit-argument"),
            (b"9".as_slice(), "digit-argument"),
            (b";".as_slice(), "vi-repeat-find"),
            (b"<".as_slice(), "vi-unindent"),
            (b">".as_slice(), "vi-indent"),
            (b"A".as_slice(), "vi-add-eol"),
            (b"B".as_slice(), "vi-backward-blank-word"),
            (b"C".as_slice(), "vi-change-eol"),
            (b"D".as_slice(), "vi-kill-eol"),
            (b"E".as_slice(), "vi-forward-blank-word-end"),
            (b"F".as_slice(), "vi-find-prev-char"),
            (b"G".as_slice(), "vi-fetch-history"),
            (b"I".as_slice(), "vi-insert-bol"),
            (b"J".as_slice(), "vi-join"),
            (b"O".as_slice(), "vi-open-line-above"),
            (b"P".as_slice(), "vi-put-before"),
            (b"R".as_slice(), "vi-replace"),
            (b"S".as_slice(), "vi-change-whole-line"),
            (b"T".as_slice(), "vi-find-prev-char-skip"),
            (b"V".as_slice(), "visual-line-mode"),
            (b"W".as_slice(), "vi-forward-blank-word"),
            (b"X".as_slice(), "vi-backward-delete-char"),
            (b"Y".as_slice(), "vi-yank-whole-line"),
            (b"^".as_slice(), "vi-first-non-blank"),
            (b"`".as_slice(), "vi-goto-mark"),
            (b"a".as_slice(), "vi-add-next"),
            (b"b".as_slice(), "vi-backward-word"),
            (b"c".as_slice(), "vi-change"),
            (b"d".as_slice(), "vi-delete"),
            (b"e".as_slice(), "vi-forward-word-end"),
            (b"f".as_slice(), "vi-find-next-char"),
            (b"gE".as_slice(), "vi-backward-blank-word-end"),
            (b"gU".as_slice(), "vi-up-case"),
            (b"ge".as_slice(), "vi-backward-word-end"),
            (b"gg".as_slice(), "beginning-of-buffer-or-history"),
            (b"gu".as_slice(), "vi-down-case"),
            (b"g~".as_slice(), "vi-oper-swap-case"),
            (b"h".as_slice(), "vi-backward-char"),
            (b"i".as_slice(), "vi-insert"),
            (b"j".as_slice(), "down-line-or-history"),
            (b"k".as_slice(), "up-line-or-history"),
            (b"l".as_slice(), "vi-forward-char"),
            (b"m".as_slice(), "vi-set-mark"),
            (b"o".as_slice(), "vi-open-line-below"),
            (b"p".as_slice(), "vi-put-after"),
            (b"r".as_slice(), "vi-replace-chars"),
            (b"s".as_slice(), "vi-substitute"),
            (b"t".as_slice(), "vi-find-next-char-skip"),
            (b"u".as_slice(), "undo"),
            (b"v".as_slice(), "visual-mode"),
            (b"w".as_slice(), "vi-forward-word"),
            (b"x".as_slice(), "vi-delete-char"),
            (b"y".as_slice(), "vi-yank"),
            (b"|".as_slice(), "vi-goto-column"),
            (b"~".as_slice(), "vi-swap-case"),
        ] {
            vicmd.insert(
                SmallBytes::from_slice(seq),
                KeyBinding::Widget(SmallBytes::from(widget)),
            );
        }
        for &(seq, macro_str) in &[
            (b"gUU".as_slice(), b"gUgU".as_slice()),
            (b"guu".as_slice(), b"gugu".as_slice()),
            (b"g~~".as_slice(), b"g~g~".as_slice()),
        ] {
            vicmd.insert(
                SmallBytes::from_slice(seq),
                KeyBinding::StringMacro(SmallBytes::from_slice(macro_str)),
            );
        }

        let mut viopp = FxHashMap::default();
        for &(seq, widget) in &[
            (b"\x1b".as_slice(), "vi-cmd-mode"),
            (b"aW".as_slice(), "select-a-blank-word"),
            (b"aa".as_slice(), "select-a-shell-word"),
            (b"aw".as_slice(), "select-a-word"),
            (b"iW".as_slice(), "select-in-blank-word"),
            (b"ia".as_slice(), "select-in-shell-word"),
            (b"iw".as_slice(), "select-in-word"),
            (b"j".as_slice(), "down-line"),
            (b"k".as_slice(), "up-line"),
        ] {
            viopp.insert(
                SmallBytes::from_slice(seq),
                KeyBinding::Widget(SmallBytes::from(widget)),
            );
        }

        let mut visual = FxHashMap::default();
        for &(seq, widget) in &[
            (b"\x1b".as_slice(), "deactivate-region"),
            (b"U".as_slice(), "vi-up-case"),
            (b"aW".as_slice(), "select-a-blank-word"),
            (b"aa".as_slice(), "select-a-shell-word"),
            (b"aw".as_slice(), "select-a-word"),
            (b"iW".as_slice(), "select-in-blank-word"),
            (b"ia".as_slice(), "select-in-shell-word"),
            (b"iw".as_slice(), "select-in-word"),
            (b"j".as_slice(), "down-line"),
            (b"k".as_slice(), "up-line"),
            (b"o".as_slice(), "exchange-point-and-mark"),
            (b"p".as_slice(), "put-replace-selection"),
            (b"u".as_slice(), "vi-down-case"),
            (b"x".as_slice(), "vi-delete"),
            (b"~".as_slice(), "vi-oper-swap-case"),
        ] {
            visual.insert(
                SmallBytes::from_slice(seq),
                KeyBinding::Widget(SmallBytes::from(widget)),
            );
        }

        let mut maps = FxHashMap::default();
        maps.insert(SmallBytes::from(".safe"), FxHashMap::default());
        maps.insert(SmallBytes::from("command"), FxHashMap::default());
        maps.insert(SmallBytes::from("emacs"), emacs);
        maps.insert(SmallBytes::from("isearch"), FxHashMap::default());
        maps.insert(SmallBytes::from("vicmd"), vicmd);
        maps.insert(SmallBytes::from("viins"), viins);
        maps.insert(SmallBytes::from("viopp"), viopp);
        maps.insert(SmallBytes::from("visual"), visual);

        let mut links = FxHashMap::default();
        links.insert(SmallBytes::from("main"), SmallBytes::from("emacs"));

        DefaultKeymaps { maps, links }
    })
}

/// ZLE keymap store (`.safe`/`command`/`emacs`/`isearch`/`main`/`vicmd`/`viins`/`viopp`/`visual`)
/// with lazy initialization so non-interactive startup allocates nothing.
#[derive(Clone, Default, Debug)]
pub struct KeymapTable {
    maps: KeymapStore,
    links: KeymapLinks,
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

    /// Binds `seq` to widget `widget` in `keymap` (following keymap links such as `main`).
    ///
    /// Returns `true` if `keymap` resolved to an existing keymap.
    pub fn bind(
        &mut self,
        keymap: &[u8],
        seq: impl Into<SmallBytes>,
        widget: impl Into<SmallBytes>,
    ) -> bool {
        self.bind_entry(keymap, seq, KeyBinding::Widget(widget.into()))
    }

    /// Binds `seq` to a string macro (`bindkey -s`) in `keymap`.
    pub fn bind_string(
        &mut self,
        keymap: &[u8],
        seq: impl Into<SmallBytes>,
        replacement: impl Into<SmallBytes>,
    ) -> bool {
        self.bind_entry(keymap, seq, KeyBinding::StringMacro(replacement.into()))
    }

    /// Inserts a typed [`KeyBinding`] entry into `keymap`.
    pub fn bind_entry(
        &mut self,
        keymap: &[u8],
        seq: impl Into<SmallBytes>,
        binding: KeyBinding,
    ) -> bool {
        self.ensure_initialized();
        let resolved = self.resolve_keymap_owned(keymap);
        let Some(bindings) = self.maps.get_mut(resolved.as_bytes()) else {
            return false;
        };
        bindings.insert(seq.into(), binding);
        true
    }

    /// Removes the binding for `seq` from `keymap`, returning the previous binding.
    pub fn unbind(&mut self, keymap: &[u8], seq: &[u8]) -> Option<KeyBinding> {
        self.ensure_initialized();
        let resolved = self.resolve_keymap_owned(keymap);
        self.maps.get_mut(resolved.as_bytes())?.remove(seq)
    }

    /// Looks up the widget name bound to `seq` in `keymap` (following links such as `main`).
    #[must_use]
    pub fn lookup(&self, keymap: &[u8], seq: &[u8]) -> Option<&SmallBytes> {
        self.lookup_binding(keymap, seq)?.as_widget()
    }

    /// Looks up the full [`KeyBinding`] bound to `seq` in `keymap` (following links).
    #[must_use]
    pub fn lookup_binding(&self, keymap: &[u8], seq: &[u8]) -> Option<&KeyBinding> {
        let (maps, links) = self.effective_tables();
        let target = resolve_link(links, keymap);
        maps.get(target)?.get(seq)
    }

    /// Returns `true` if `keymap` has any binding strictly longer than `prefix` starting with `prefix`.
    #[must_use]
    pub fn has_longer_prefix(&self, keymap: &[u8], prefix: &[u8]) -> bool {
        let (maps, links) = self.effective_tables();
        let target = resolve_link(links, keymap);
        let Some(bindings) = maps.get(target) else {
            return false;
        };
        bindings
            .keys()
            .any(|k| k.as_bytes().len() > prefix.len() && k.as_bytes().starts_with(prefix))
    }

    /// Deletes keymap or link `name` (`bindkey -D name`), protecting `.safe`.
    pub fn delete_keymap(&mut self, name: &[u8]) -> bool {
        if name == b".safe" {
            return false;
        }
        self.ensure_initialized();
        let removed_link = self.links.remove(name).is_some();
        let removed_map = self.maps.remove(name).is_some();
        if removed_map {
            self.links.retain(|_, target| target.as_bytes() != name);
        }
        removed_link || removed_map
    }

    /// Deletes all existing keymaps and restores Zsh default keymaps (`bindkey -d`).
    pub fn reset_defaults(&mut self) {
        let defaults = default_keymaps();
        self.maps = defaults.maps.clone();
        self.links = defaults.links.clone();
        self.initialized = true;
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
    pub fn keymap_bindings(&self, keymap: &[u8]) -> Option<&FxHashMap<SmallBytes, KeyBinding>> {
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

    fn effective_tables(&self) -> (&KeymapStore, &KeymapLinks) {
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
