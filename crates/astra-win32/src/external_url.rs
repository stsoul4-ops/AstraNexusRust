/// Validates that an external Telegram URL matches the strict allow-list
/// (`https://t.me/...` or `tg://proxy?...`) before handing it to the OS shell.
pub fn validate_external_telegram_url(url: &str) -> Result<String, String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("Пустая ссылка Telegram".into());
    }
    if trimmed.len() > 1024 {
        return Err("Ссылка Telegram превышает допустимую длину".into());
    }
    if trimmed.contains("..")
        || trimmed.chars().any(|c| {
            c.is_control()
                || c.is_whitespace()
                || matches!(c, '"' | '\'' | '`' | '\\' | '<' | '>' | '|' | ';' | '$')
        })
    {
        return Err("Ссылка Telegram содержит недопустимые символы".into());
    }

    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("https://t.me/") {
        let valid_target = rest
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_');
        if !valid_target {
            return Err("Некорректная ссылка бота https://t.me/...".into());
        }
        return Ok(trimmed.to_string());
    }

    if let Some(rest) = lower.strip_prefix("tg://proxy?") {
        if rest.is_empty() {
            return Err("Пустые параметры прокси tg://proxy?".into());
        }
        return Ok(trimmed.to_string());
    }

    Err("Разрешены только ссылки https://t.me/ и tg://proxy?".into())
}

/// Opens a validated external Telegram URL using Win32 `ShellExecuteW`.
#[cfg(target_os = "windows")]
pub fn open_external_url(url: &str) -> Result<(), String> {
    use std::ptr;

    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let clean = validate_external_telegram_url(url)?;
    let verb_w: Vec<u16> = "open\0".encode_utf16().collect();
    let url_w: Vec<u16> = clean.encode_utf16().chain(std::iter::once(0)).collect();

    let res = unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            verb_w.as_ptr(),
            url_w.as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if (res as isize) <= 32 {
        return Err(format!(
            "Не удалось открыть ссылку через ShellExecuteW (код {})",
            res as isize
        ));
    }
    Ok(())
}

/// Non-Windows placeholder; non-Windows desktop hooks handle launching directly.
#[cfg(not(target_os = "windows"))]
pub fn open_external_url(url: &str) -> Result<(), String> {
    let _ = validate_external_telegram_url(url)?;
    Err("ShellExecuteW доступен только на Windows".into())
}

#[cfg(test)]
mod tests {
    use super::validate_external_telegram_url;

    #[test]
    fn allowlists_tme_and_tg_proxy_urls_only() {
        assert_eq!(
            validate_external_telegram_url("  https://t.me/astra_bot?start=reg_1234abcd  ")
                .unwrap(),
            "https://t.me/astra_bot?start=reg_1234abcd"
        );
        assert_eq!(
            validate_external_telegram_url(
                "tg://proxy?server=31.57.13.130&port=4443&secret=ee123456"
            )
            .unwrap(),
            "tg://proxy?server=31.57.13.130&port=4443&secret=ee123456"
        );

        for bad in [
            "",
            "https://t.me/",
            "tg://proxy?",
            "javascript:alert(1)",
            "file:///C:/Windows/System32/cmd.exe",
            "https://evil.com/phish",
            "cmd.exe /c calc",
            "https://t.me/bot?start=a b",
            "https://t.me/bot?start=a\nb",
            "https://t.me/bot?start=a\"b",
            "https://t.me/bot?start=../etc",
        ] {
            assert!(
                validate_external_telegram_url(bad).is_err(),
                "expected URL to be rejected: {bad:?}"
            );
        }
    }
}
