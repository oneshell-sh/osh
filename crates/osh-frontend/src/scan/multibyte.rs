/// Non-UTF-8 multibyte encodings whose trail bytes can collide with ASCII (`\\`, `"`).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum MultibyteEncoding {
    None,
    Big5,
    Gbk,
    ShiftJis,
}

impl MultibyteEncoding {
    /// Resolves the active multibyte encoding from `LC_ALL` / `LC_CTYPE` / `LANG`.
    #[must_use]
    pub(crate) fn from_env() -> Self {
        for key in ["LC_ALL", "LC_CTYPE", "LANG"] {
            let Some(val) = std::env::var_os(key) else {
                continue;
            };
            if val.is_empty() {
                continue;
            }
            let s = val.to_string_lossy();
            let charset = s.split_once('.').map_or("", |(_, rest)| {
                rest.split_once('@').map_or(rest, |(cs, _)| cs)
            });
            let norm: String = charset
                .bytes()
                .filter(|b| !matches!(b, b'-' | b'_' | b'.'))
                .map(|b| b.to_ascii_lowercase() as char)
                .collect();
            return match norm.as_str() {
                "big5" | "big5hkscs" => Self::Big5,
                "gbk" | "gb18030" | "cp936" => Self::Gbk,
                "sjis" | "shiftjis" | "cp932" => Self::ShiftJis,
                _ => Self::None,
            };
        }
        Self::None
    }

    /// Byte length of the character at `bytes[i]`, resolving lazily from env for non-ASCII.
    #[inline]
    pub(crate) fn step_bytes(mb: &mut Option<Self>, bytes: &[u8], i: usize) -> usize {
        let Some(&lead) = bytes.get(i) else {
            return 0;
        };
        if lead < 0x80 {
            return 1;
        }
        mb.get_or_insert_with(Self::from_env).char_len(bytes, i)
    }

    /// Returns the byte length of the character starting at `bytes[i]`.
    #[inline]
    #[must_use]
    pub(crate) fn char_len(self, bytes: &[u8], i: usize) -> usize {
        let Some(&lead) = bytes.get(i) else {
            return 0;
        };
        if lead < 0x80 {
            return 1;
        }
        match self {
            Self::None => 1,
            Self::Big5 => {
                if (0x81..=0xfe).contains(&lead)
                    && matches!(bytes.get(i + 1), Some(0x40..=0x7e | 0xa1..=0xfe))
                {
                    2
                } else {
                    1
                }
            }
            Self::Gbk => {
                if (0x81..=0xfe).contains(&lead) {
                    if matches!(bytes.get(i + 1), Some(0x30..=0x39))
                        && matches!(bytes.get(i + 2), Some(0x81..=0xfe))
                        && matches!(bytes.get(i + 3), Some(0x30..=0x39))
                    {
                        4
                    } else if matches!(bytes.get(i + 1), Some(0x40..=0x7e | 0x80..=0xfe)) {
                        2
                    } else {
                        1
                    }
                } else {
                    1
                }
            }
            Self::ShiftJis => {
                if matches!(lead, 0x81..=0x9f | 0xe0..=0xfc)
                    && matches!(bytes.get(i + 1), Some(0x40..=0x7e | 0x80..=0xfc))
                {
                    2
                } else {
                    1
                }
            }
        }
    }
}
