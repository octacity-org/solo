//! The system's spell checker, for text boxes with `spellCheck`.
//!
//! macOS uses `NSSpellChecker`. Linux uses Enchant, loaded when first needed
//! so that Solo does not depend on it; without it, or without a dictionary
//! for the user's language, nothing counts as misspelled. Windows has no
//! implementation yet. Call these on the UI thread.

use std::ops::Range;

/// The byte ranges of the misspelled words in `text`, in order.
pub(crate) fn check(text: &str) -> Vec<Range<usize>> {
    platform::check(text)
}

/// Replacements for the misspelled `word`, best first.
pub(crate) fn suggestions(word: &str) -> Vec<String> {
    platform::suggestions(word)
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ops::Range;

    use objc2_app_kit::NSSpellChecker;
    use objc2_foundation::{NSRange, NSString};

    pub fn check(text: &str) -> Vec<Range<usize>> {
        if !text.contains(char::is_alphabetic) {
            return Vec::new();
        }
        let checker = NSSpellChecker::sharedSpellChecker();
        let string = NSString::from_str(text);
        let mut found = Vec::new();
        // Walks `text` once, turning ascending UTF-16 offsets into bytes.
        let mut chars = text.char_indices();
        let mut units = 0;
        let mut byte_at = |target: usize| {
            while units < target {
                match chars.next() {
                    Some((_, character)) => units += character.len_utf16(),
                    None => break,
                }
            }
            chars.offset()
        };
        let mut from = 0;
        loop {
            // SAFETY: a null word count is allowed: the count is not wanted.
            let range = unsafe {
                checker.checkSpellingOfString_startingAt_language_wrap_inSpellDocumentWithTag_wordCount(
                    &string,
                    from as isize,
                    None,
                    false,
                    0,
                    std::ptr::null_mut(),
                )
            };
            let end = range.location.saturating_add(range.length);
            if range.length == 0 || range.location < from || end > string.length() {
                return found;
            }
            let start = byte_at(range.location);
            found.push(start..byte_at(end));
            from = end;
        }
    }

    pub fn suggestions(word: &str) -> Vec<String> {
        let string = NSString::from_str(word);
        NSSpellChecker::sharedSpellChecker()
            .guessesForWordRange_inString_language_inSpellDocumentWithTag(
                NSRange::new(0, string.length()),
                &string,
                None,
                0,
            )
            .map(|guesses| guesses.iter().map(|guess| guess.to_string()).collect())
            .unwrap_or_default()
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
mod platform {
    use std::ffi::{c_char, c_int, c_void, CStr, CString};
    use std::ops::Range;

    use unicode_segmentation::UnicodeSegmentation;

    /// Enchant's dictionary for the user's language. Kept for the life of
    /// the process, as is the library.
    struct Dictionary {
        dict: *mut c_void,
        check: unsafe extern "C" fn(*mut c_void, *const c_char, isize) -> c_int,
        suggest:
            unsafe extern "C" fn(*mut c_void, *const c_char, isize, *mut usize) -> *mut *mut c_char,
        free_list: unsafe extern "C" fn(*mut c_void, *mut *mut c_char),
    }

    thread_local! {
        static DICTIONARY: Option<Dictionary> = Dictionary::open();
    }

    /// The language of a locale such as `en_US.UTF-8`; `C` means English.
    pub(super) fn language_of(locale: &str) -> &str {
        let language = locale.split(['.', '@']).next().unwrap_or_default();
        match language {
            "" | "C" | "POSIX" => "en_US",
            language => language,
        }
    }

    impl Dictionary {
        fn open() -> Option<Self> {
            let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
                .iter()
                .filter_map(|name| std::env::var(name).ok())
                .find(|value| !value.is_empty())
                .unwrap_or_default();
            let language = CString::new(language_of(&locale)).ok()?;
            // SAFETY: the signatures are those of enchant.h, version 2, and
            // the library is never unloaded.
            unsafe {
                let library = libc::dlopen(c"libenchant-2.so.2".as_ptr(), libc::RTLD_NOW);
                if library.is_null() {
                    log::info!("spellCheck: Enchant is not installed");
                    return None;
                }
                let symbol = |name: &CStr| {
                    let symbol = libc::dlsym(library, name.as_ptr());
                    (!symbol.is_null()).then_some(symbol)
                };
                let init: unsafe extern "C" fn() -> *mut c_void =
                    std::mem::transmute(symbol(c"enchant_broker_init")?);
                let request: unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void =
                    std::mem::transmute(symbol(c"enchant_broker_request_dict")?);
                let check = std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(*mut c_void, *const c_char, isize) -> c_int,
                >(symbol(c"enchant_dict_check")?);
                let suggest = std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(
                        *mut c_void,
                        *const c_char,
                        isize,
                        *mut usize,
                    ) -> *mut *mut c_char,
                >(symbol(c"enchant_dict_suggest")?);
                let free_list = std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(*mut c_void, *mut *mut c_char),
                >(symbol(c"enchant_dict_free_string_list")?);
                let broker = init();
                if broker.is_null() {
                    return None;
                }
                let dict = request(broker, language.as_ptr());
                if dict.is_null() {
                    log::info!("spellCheck: Enchant has no dictionary for {language:?}");
                    return None;
                }
                Some(Self { dict, check, suggest, free_list })
            }
        }
    }

    /// Words worth checking: not numbers, identifiers or acronyms.
    pub(super) fn is_prose(word: &str) -> bool {
        word.chars().all(|c| c.is_alphabetic() || c == '\'' || c == '\u{2019}')
            && !(word.chars().count() > 1 && word.chars().all(|c| !c.is_lowercase()))
    }

    pub fn check(text: &str) -> Vec<Range<usize>> {
        DICTIONARY.with(|dictionary| {
            let Some(dictionary) = dictionary else {
                return Vec::new();
            };
            text.unicode_word_indices()
                .filter(|(_, word)| is_prose(word))
                // SAFETY: Enchant reads `word.len()` bytes and keeps nothing.
                .filter(|(_, word)| unsafe {
                    (dictionary.check)(dictionary.dict, word.as_ptr().cast(), word.len() as isize) > 0
                })
                .map(|(start, word)| start..start + word.len())
                .collect()
        })
    }

    pub fn suggestions(word: &str) -> Vec<String> {
        DICTIONARY.with(|dictionary| {
            let Some(dictionary) = dictionary else {
                return Vec::new();
            };
            let mut count = 0;
            // SAFETY: Enchant returns `count` C strings, valid until the list
            // is freed below.
            unsafe {
                let list = (dictionary.suggest)(
                    dictionary.dict,
                    word.as_ptr().cast(),
                    word.len() as isize,
                    &mut count,
                );
                if list.is_null() {
                    return Vec::new();
                }
                let words = (0..count)
                    .map(|index| CStr::from_ptr(*list.add(index)).to_string_lossy().into_owned())
                    .collect();
                (dictionary.free_list)(dictionary.dict, list);
                words
            }
        })
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "freebsd")))]
mod platform {
    use std::ops::Range;

    pub fn check(_text: &str) -> Vec<Range<usize>> {
        Vec::new()
    }

    pub fn suggestions(_word: &str) -> Vec<String> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "macos")]
    #[test]
    fn finds_misspelled_words_by_byte_range() {
        // Wrong in every language: macOS picks the language by itself.
        let text = "🙂 I recieve an errror.";
        let words: Vec<_> = super::check(text).into_iter().map(|range| &text[range]).collect();
        assert_eq!(words, ["recieve", "errror"]);
        assert!(super::suggestions("recieve").iter().any(|word| word == "receive"));
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    #[test]
    fn picks_the_language_and_the_words_to_check() {
        use super::platform::{is_prose, language_of};
        assert_eq!(language_of("de_DE.UTF-8"), "de_DE");
        assert_eq!(language_of("C.UTF-8"), "en_US");
        assert!(is_prose("can't") && is_prose("I"));
        assert!(!is_prose("snake_case") && !is_prose("HTML") && !is_prose("v2"));
    }
}
