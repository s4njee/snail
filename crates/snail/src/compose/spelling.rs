use std::{collections::HashMap, ops::Range};

use gpui::Action;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Action, Clone, Debug, PartialEq, Eq)]
#[action(namespace = snail, no_json)]
pub struct SpellEdit {
    pub at: Range<usize>,
    pub word: String,
    pub replacement: Option<String>,
}

/// UI-thread-owned so the native objects keep their AppKit/COM affinity. Native requests are
/// word-sized and cached while editing. Suggestions are only fetched for the word clicked.
pub struct Spelling {
    platform: Option<native::Checker>,
    cache: HashMap<String, bool>,
    pub mistakes: Vec<(Range<usize>, String)>,
}

impl Spelling {
    pub fn new() -> Self {
        Self {
            platform: native::Checker::new(),
            cache: HashMap::new(),
            mistakes: Vec::new(),
        }
    }

    pub fn check(&mut self, text: &str) {
        self.mistakes.clear();
        let Some(checker) = &self.platform else {
            return;
        };
        if self.cache.len() > 10_000 {
            self.cache.clear();
        }
        let mut offset = 0;
        for line in text.split_inclusive('\n') {
            let start = offset;
            offset += line.len();
            if offset > 48_000
                || matches!(
                    line.trim(),
                    "--" | "---------- Forwarded message ----------"
                )
            {
                break;
            }
            if line.trim_start().starts_with('>') {
                continue;
            }
            for (chunk_start, chunk) in non_space_chunks(line) {
                if chunk.contains(['@', '<', '>'])
                    || chunk.contains("://")
                    || chunk.starts_with("www.")
                {
                    continue;
                }
                for (relative, word) in chunk.unicode_word_indices() {
                    if word.len() > 96
                        || word.chars().count() < 2
                        || word.contains(char::is_numeric)
                    {
                        continue;
                    }
                    let start = start + chunk_start + relative;
                    if !*self
                        .cache
                        .entry(word.to_owned())
                        .or_insert_with(|| checker.correct(word))
                    {
                        self.mistakes
                            .push((start..start + word.len(), word.to_owned()));
                    }
                }
            }
        }
    }

    pub fn suggestions(&self, word: &str) -> Vec<String> {
        self.platform
            .as_ref()
            .map(|checker| checker.suggest(word))
            .unwrap_or_default()
    }

    pub fn learn(&mut self, word: &str) {
        if let Some(checker) = &self.platform {
            checker.learn(word);
            self.cache.clear();
        }
    }
}

fn non_space_chunks(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut chunks = text
        .split_inclusive(char::is_whitespace)
        .scan(0, |offset, chunk| {
            let at = *offset;
            *offset += chunk.len();
            Some((at, chunk.trim_end()))
        });
    std::iter::from_fn(move || chunks.find(|(_, chunk)| !chunk.is_empty()))
}

#[cfg(target_os = "linux")]
mod native {
    use std::ffi::{CStr, CString, c_char, c_int, c_void};
    use std::ptr::NonNull;

    type Handle = *mut c_void;
    type Check = unsafe extern "C" fn(Handle, *const c_char, isize) -> c_int;
    type Suggest =
        unsafe extern "C" fn(Handle, *const c_char, isize, *mut usize) -> *mut *mut c_char;
    type Add = unsafe extern "C" fn(Handle, *const c_char, isize);

    pub struct Checker {
        broker: NonNull<c_void>,
        dicts: Vec<NonNull<c_void>>,
        free_dict: unsafe extern "C" fn(Handle, Handle),
        free_broker: unsafe extern "C" fn(Handle),
        free_words: unsafe extern "C" fn(Handle, *mut *mut c_char),
        check: Check,
        suggest: Suggest,
        add: Add,
        _lib: libloading::Library,
    }

    impl Checker {
        pub fn new() -> Option<Self> {
            // Resolve all symbols before allocating the broker. Keep the library alive until after
            // both the dictionaries and broker are released in Drop.
            unsafe {
                let lib = libloading::Library::new("libenchant-2.so.2").ok()?;
                let init = *lib
                    .get::<unsafe extern "C" fn() -> Handle>(b"enchant_broker_init\0")
                    .ok()?;
                let request = *lib
                    .get::<unsafe extern "C" fn(Handle, *const c_char) -> Handle>(
                        b"enchant_broker_request_dict\0",
                    )
                    .ok()?;
                let free_dict = *lib.get(b"enchant_broker_free_dict\0").ok()?;
                let free_broker = *lib.get(b"enchant_broker_free\0").ok()?;
                let free_words = *lib.get(b"enchant_dict_free_string_list\0").ok()?;
                let check = *lib.get(b"enchant_dict_check\0").ok()?;
                let suggest = *lib.get(b"enchant_dict_suggest\0").ok()?;
                let add = *lib.get(b"enchant_dict_add\0").ok()?;
                let broker = NonNull::new(init())?;
                let mut this = Self {
                    broker,
                    dicts: Vec::new(),
                    free_dict,
                    free_broker,
                    free_words,
                    check,
                    suggest,
                    add,
                    _lib: lib,
                };
                for language in languages() {
                    let base = language.split('_').next().unwrap_or(&language);
                    for tag in [&language, base] {
                        let Ok(tag) = CString::new(tag) else { continue };
                        if let Some(dict) = NonNull::new(request(broker.as_ptr(), tag.as_ptr())) {
                            if this.dicts.contains(&dict) {
                                free_dict(broker.as_ptr(), dict.as_ptr());
                            } else {
                                this.dicts.push(dict);
                            }
                            break;
                        }
                    }
                }
                (!this.dicts.is_empty()).then_some(this)
            }
        }

        pub fn correct(&self, word: &str) -> bool {
            // A negative result is a backend error, not a spelling mistake.
            let Ok(word) = CString::new(word) else {
                return true;
            };
            unsafe {
                self.dicts
                    .iter()
                    .any(|dict| (self.check)(dict.as_ptr(), word.as_ptr(), -1) <= 0)
            }
        }

        pub fn suggest(&self, word: &str) -> Vec<String> {
            let Ok(word) = CString::new(word) else {
                return Vec::new();
            };
            let mut result = Vec::new();
            unsafe {
                for dict in &self.dicts {
                    let mut count = 0;
                    let list = (self.suggest)(dict.as_ptr(), word.as_ptr(), -1, &mut count);
                    if list.is_null() {
                        continue;
                    }
                    for entry in std::slice::from_raw_parts(list, count.min(8)) {
                        if !entry.is_null()
                            && let Ok(word) = CStr::from_ptr(*entry).to_str()
                            && !result.iter().any(|item| item == word)
                        {
                            result.push(word.to_owned());
                        }
                    }
                    (self.free_words)(dict.as_ptr(), list);
                }
            }
            result.truncate(8);
            result
        }

        pub fn learn(&self, word: &str) {
            let Ok(word) = CString::new(word) else {
                return;
            };
            if let Some(dict) = self.dicts.first() {
                unsafe { (self.add)(dict.as_ptr(), word.as_ptr(), -1) }
            }
        }
    }

    impl Drop for Checker {
        fn drop(&mut self) {
            unsafe {
                for dict in self.dicts.drain(..) {
                    (self.free_dict)(self.broker.as_ptr(), dict.as_ptr());
                }
                (self.free_broker)(self.broker.as_ptr());
            }
        }
    }

    fn languages() -> Vec<String> {
        let preferred = std::env::var("LANGUAGE").unwrap_or_default();
        let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
            .into_iter()
            .find_map(|key| std::env::var(key).ok().filter(|val| !val.is_empty()))
            .unwrap_or_default();
        let mut tags: Vec<_> = preferred
            .split(':')
            .chain(std::iter::once(locale.as_str()))
            .map(|tag| tag.split(['.', '@']).next().unwrap_or("").replace('-', "_"))
            .filter(|tag| !tag.is_empty() && !matches!(tag.as_str(), "C" | "POSIX"))
            .collect();
        if tags.is_empty() {
            tags.push("en_US".to_owned());
        }
        tags
    }
}

#[cfg(target_os = "macos")]
mod native {
    use objc2::rc::Retained;
    use objc2_app_kit::NSSpellChecker;
    use objc2_foundation::{NSRange, NSString};

    pub struct Checker {
        checker: Retained<NSSpellChecker>,
        languages: Vec<Option<Retained<NSString>>>,
    }

    impl Checker {
        pub fn new() -> Option<Self> {
            objc2::MainThreadMarker::new()?;
            let checker = NSSpellChecker::sharedSpellChecker();
            let preferred = checker.userPreferredLanguages();
            let languages = if preferred.is_empty() {
                vec![None]
            } else {
                preferred.to_vec().into_iter().take(8).map(Some).collect()
            };
            Some(Self { checker, languages })
        }

        pub fn correct(&self, word: &str) -> bool {
            let word = NSString::from_str(word);
            self.languages.iter().any(|language| {
                let range = unsafe { self.checker.checkSpellingOfString_startingAt_language_wrap_inSpellDocumentWithTag_wordCount(
                    &word, 0, language.as_deref(), false, 0, std::ptr::null_mut()) };
                range.length == 0
            })
        }

        pub fn suggest(&self, word: &str) -> Vec<String> {
            let word = NSString::from_str(word);
            let range = NSRange::new(0, word.length());
            let mut result = Vec::new();
            for language in &self.languages {
                if let Some(items) = self
                    .checker
                    .guessesForWordRange_inString_language_inSpellDocumentWithTag(
                        range,
                        &word,
                        language.as_deref(),
                        0,
                    )
                {
                    for word in items.to_vec() {
                        let word = word.to_string();
                        if !result.contains(&word) {
                            result.push(word);
                        }
                        if result.len() >= 8 {
                            return result;
                        }
                    }
                }
            }
            result
        }

        pub fn learn(&self, word: &str) {
            self.checker.learnWord(&NSString::from_str(word));
        }
    }
}

#[cfg(target_os = "windows")]
mod native {
    use windows::Win32::{Globalization::*, System::Com::*};
    use windows::core::{PCWSTR, PWSTR};

    pub struct Checker {
        checkers: Vec<ISpellChecker>,
        owns_com: bool,
    }

    impl Checker {
        pub fn new() -> Option<Self> {
            unsafe {
                let owns_com = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
                let mut this = Self {
                    checkers: Vec::new(),
                    owns_com,
                };
                let factory: ISpellCheckerFactory =
                    CoCreateInstance(&SpellCheckerFactory, None, CLSCTX_INPROC_SERVER).ok()?;
                let mut size = 0;
                let mut count = 0;
                let mut tags = Vec::new();
                if GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, None, &mut size)
                    .is_ok()
                    && size > 0
                {
                    let mut names = vec![0; size as usize];
                    if GetUserPreferredUILanguages(
                        MUI_LANGUAGE_NAME,
                        &mut count,
                        Some(PWSTR(names.as_mut_ptr())),
                        &mut size,
                    )
                    .is_ok()
                    {
                        tags.extend(
                            names
                                .split(|item| *item == 0)
                                .filter(|tag| !tag.is_empty())
                                .map(String::from_utf16_lossy),
                        );
                    }
                }
                let mut locale = [0; 85];
                let len = GetUserDefaultLocaleName(&mut locale);
                if len > 1 {
                    tags.insert(0, String::from_utf16_lossy(&locale[..len as usize - 1]));
                }
                tags.dedup();
                for tag in tags.iter().take(8) {
                    let tag = wide(tag);
                    if let Ok(checker) = factory.CreateSpellChecker(PCWSTR(tag.as_ptr())) {
                        this.checkers.push(checker);
                    }
                }
                (!this.checkers.is_empty()).then_some(this)
            }
        }

        pub fn correct(&self, word: &str) -> bool {
            let word = wide(word);
            self.checkers.iter().any(|checker| unsafe {
                checker
                    .Check(PCWSTR(word.as_ptr()))
                    .ok()
                    .is_none_or(|issues| {
                        let mut issue = None;
                        issues.Next(&mut issue).is_err() || issue.is_none()
                    })
            })
        }

        pub fn suggest(&self, word: &str) -> Vec<String> {
            let word = wide(word);
            let mut result = Vec::new();
            unsafe {
                for checker in &self.checkers {
                    let Ok(items) = checker.Suggest(PCWSTR(word.as_ptr())) else {
                        continue;
                    };
                    while result.len() < 8 {
                        let mut items_out = [PWSTR::null()];
                        let mut count = 0;
                        if items.Next(&mut items_out, Some(&mut count)).is_err() || count == 0 {
                            break;
                        }
                        let ptr = items_out[0];
                        if ptr.is_null() {
                            break;
                        }
                        let candidate = ptr.to_string();
                        CoTaskMemFree(Some(ptr.0.cast()));
                        if let Ok(candidate) = candidate
                            && !result.contains(&candidate)
                        {
                            result.push(candidate);
                        }
                    }
                }
            }
            result
        }

        pub fn learn(&self, word: &str) {
            let word = wide(word);
            if let Some(checker) = self.checkers.first() {
                let _ = unsafe { checker.Add(PCWSTR(word.as_ptr())) };
            }
        }
    }

    impl Drop for Checker {
        fn drop(&mut self) {
            self.checkers.clear();
            if self.owns_com {
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }

    fn wide(input: &str) -> Vec<u16> {
        input.encode_utf16().chain([0]).collect()
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
mod native {
    pub struct Checker;
    impl Checker {
        pub fn new() -> Option<Self> {
            None
        }
        pub fn correct(&self, _: &str) -> bool {
            true
        }
        pub fn suggest(&self, _: &str) -> Vec<String> {
            Vec::new()
        }
        pub fn learn(&self, _: &str) {}
    }
}
