//! Persisted settings and UI preference toggles.

use std::time::{Duration, Instant};

use crate::i18n::Lang;

use super::super::{RockCastApp, messages::UiMsg};

fn normalize_communication_language(code: &str) -> Option<String> {
    let code = code.trim();
    (!code.is_empty()).then(|| code.to_ascii_lowercase())
}

fn normalize_microphone_name(name: &str) -> Option<String> {
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

fn short_microphone_name(name: &str) -> String {
    const MAX_CHARS: usize = 24;
    let name = name.trim();
    let mut chars = name.chars();
    let prefix: String = chars.by_ref().take(MAX_CHARS).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn resolve_effective_communication_language(
    saved: &str,
    ui_lang: Lang,
    languages: &[crate::rockserver::LanguageSummary],
    loaded: bool,
) -> String {
    if loaded && languages.is_empty() {
        return "en".to_owned();
    }
    if languages.is_empty() || languages.iter().any(|language| language.code == saved) {
        return saved.to_owned();
    }
    let ui_code = match ui_lang {
        Lang::Ru => "ru",
        Lang::En => "en",
    };
    if languages.iter().any(|language| language.code == ui_code) {
        return ui_code.to_owned();
    }
    languages[0].code.clone()
}

fn communication_language_options_for(
    languages: &[crate::rockserver::LanguageSummary],
) -> Vec<(String, String)> {
    if languages.is_empty() {
        return vec![
            ("ru".into(), Lang::Ru.native_name().into()),
            ("en".into(), Lang::En.native_name().into()),
        ];
    }
    languages
        .iter()
        .map(|language| (language.code.clone(), language.display_name.clone()))
        .collect()
}

impl RockCastApp {
    /// Effective communication language code for text search and voice.
    /// Unset settings follow the UI language; a saved code that is missing from
    /// the fetched server list falls back to the UI language or the first
    /// published language.
    pub(in crate::app) fn effective_communication_language(&self) -> String {
        let saved = self.settings.effective_communication_language(self.lang);
        resolve_effective_communication_language(
            &saved,
            self.lang,
            &self.communication_languages,
            self.communication_languages_loaded,
        )
    }

    pub(in crate::app) fn communication_language_options(&self) -> Vec<(String, String)> {
        communication_language_options_for(&self.communication_languages)
    }

    pub(in crate::app) fn communication_language_label(&self) -> String {
        let code = self.effective_communication_language();
        self.communication_language_options()
            .into_iter()
            .find_map(|(option, label)| (option == code).then_some(label))
            .unwrap_or(code)
    }

    pub(in crate::app) fn configured_communication_language(&self) -> Option<String> {
        self.settings
            .communication_language
            .as_deref()
            .and_then(normalize_communication_language)
    }

    pub(in crate::app) fn apply_account_communication_language(&mut self, language: Option<&str>) {
        let Some(code) = language.and_then(normalize_communication_language) else {
            return;
        };
        if self.settings.communication_language.as_deref() == Some(code.as_str()) {
            return;
        }
        log::info!("account communication language applied locally: {code}");
        self.settings.communication_language = Some(code);
        self.mark_settings_dirty();
        self.persist_settings_if_needed(true);
    }

    pub(in crate::app) fn refresh_microphones(&mut self) {
        self.microphone_devices = crate::voice::input_microphone_names();
        log::info!(
            "voice input devices refreshed: count={} devices={:?}",
            self.microphone_devices.len(),
            self.microphone_devices
        );
    }

    /// Label shown in the header microphone menu (shortened device name or default).
    pub(in crate::app) fn microphone_label(&self) -> String {
        match self
            .settings
            .voice_microphone
            .as_deref()
            .and_then(normalize_microphone_name)
        {
            Some(name) => short_microphone_name(&name),
            None => self.lang.t().microphone_default_short.to_owned(),
        }
    }

    pub(in crate::app) fn set_voice_microphone(&mut self, name: Option<String>) {
        let normalized = name.as_deref().and_then(normalize_microphone_name);
        if self.settings.voice_microphone == normalized {
            return;
        }
        log::info!(
            "voice microphone selected: {}",
            normalized.as_deref().unwrap_or("<windows default>")
        );
        self.settings.voice_microphone = normalized;
        self.mark_settings_dirty();
        self.persist_settings_if_needed(true);
    }

    pub(in crate::app) fn set_communication_language(&mut self, code: String) {
        let Some(code) = normalize_communication_language(&code) else {
            return;
        };
        if self.settings.communication_language.as_deref() == Some(code.as_str()) {
            return;
        }
        self.settings.communication_language = Some(code.clone());
        self.mark_settings_dirty();
        self.persist_settings_if_needed(true);
        log::info!("communication language selected: {code}");
        if !crate::app::account_session_active(&self.account_state) {
            self.account_language_sync.clear();
            return;
        }
        self.spawn_account_language_sync(code);
    }

    pub(in crate::app) fn spawn_account_language_sync(&mut self, code: String) {
        let generation = self.account_language_sync.request(code.clone());
        match &mut self.account_state {
            crate::app::AccountUiState::Connected { context, .. }
            | crate::app::AccountUiState::ConnectedFirstTime { context } => {
                context.profile.language = Some(code.clone());
            }
            _ => {}
        }
        let tx = self.ui_tx.clone();
        let rockserver = self.rockserver.clone();
        let result_code = code.clone();
        if self
            .background
            .spawn(move |_| {
                let client = crate::session::AccountClient::new(
                    rockserver,
                    crate::session::OsCredentialStore,
                );
                let result = client.set_account_language(Some(&result_code));
                let _ = tx.send(UiMsg::AccountLanguageSaved {
                    generation,
                    code: result_code,
                    result,
                });
            })
            .is_err()
        {
            log::warn!("account communication language save skipped: background runtime busy");
            self.status = self.lang.t().background_busy.into();
        }
    }

    /// Retries a pending account language update or pushes an explicit local
    /// preference to an account that has no language configured yet.
    pub(in crate::app) fn sync_account_language_after_account_load(&mut self) {
        if !crate::app::account_session_active(&self.account_state) {
            return;
        }
        if let Some(pending) = self.account_language_sync.pending().map(str::to_owned) {
            self.spawn_account_language_sync(pending);
            return;
        }
        let Some(configured) = self.configured_communication_language() else {
            return;
        };
        let server_language_missing = match &self.account_state {
            crate::app::AccountUiState::Connected { context, .. }
            | crate::app::AccountUiState::ConnectedFirstTime { context } => {
                context.profile.language.is_none()
            }
            _ => false,
        };
        if server_language_missing {
            self.spawn_account_language_sync(configured);
        }
    }

    pub(in crate::app) fn restore_station_selection(&mut self) {
        self.selected_station = resolve_station_selection(
            self.playback_station_id.as_deref(),
            self.settings.station_url.as_deref(),
            self.selected_station,
            &self.stations,
        );
    }

    pub(in crate::app) fn restore_device_selection(&mut self) {
        if self.devices.is_empty() {
            self.selected_device = None;
            return;
        }
        if let Some(id) = self.settings.device_id.as_ref()
            && let Some(i) = self.devices.iter().position(|d| d.id() == id)
        {
            self.selected_device = Some(i);
            return;
        }
        // A fresh profile must never start audio on a network receiver
        // unexpectedly. Local devices are ordered with the Windows default first.
        self.selected_device = self
            .devices
            .iter()
            .position(|device| device.is_local())
            .or(Some(0));
    }

    pub(in crate::app) fn mark_settings_dirty(&mut self) {
        self.settings.volume = self.volume;
        self.settings.eq_enabled = self.eq_enabled;
        self.settings.language = self.lang;
        self.settings.station_name_col_w = self.station_name_col_w;
        self.settings.station_meta_col_w = self.station_meta_col_w;
        if let Some(url) = self
            .selected_station
            .and_then(|i| self.stations.get(i).map(|s| s.url.clone()))
        {
            self.settings.station_url = Some(url);
        }
        // Don't clear saved device while the list is still empty / loading.
        if let Some(id) = self
            .selected_device
            .and_then(|i| self.devices.get(i).map(|d| d.id().to_string()))
        {
            self.settings.device_id = Some(id);
        }
        self.settings_dirty = true;
    }

    pub(in crate::app) fn persist_settings_if_needed(&mut self, force: bool) {
        if !self.settings_dirty {
            return;
        }
        if !force && self.last_settings_save.elapsed() < Duration::from_millis(400) {
            return;
        }
        self.settings_dirty = false;
        self.last_settings_save = Instant::now();
        if let Err(error) = self.settings_writer.save(self.settings.clone()) {
            log::warn!("failed to queue settings save: {error}");
        }
    }

    pub(in crate::app) fn apply_volume_if_needed(&mut self) {
        // Volume goes out via vol_tx as soon as the slider moves.
        self.persist_settings_if_needed(false);
    }

    pub(in crate::app) fn set_eq_enabled(&mut self, enabled: bool) {
        if self.eq_enabled == enabled {
            return;
        }
        self.eq_enabled = enabled;
        self.eq_repaint_next = Instant::now();
        self.mark_settings_dirty();
        self.persist_settings_if_needed(true);
        self.sync_spectrum();
    }

    pub(in crate::app) fn set_language(&mut self, ctx: &egui::Context, lang: Lang) {
        self.lang = lang;
        self.mark_settings_dirty();
        self.persist_settings_if_needed(true);
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(
            lang.t().window_title.to_string(),
        ));
        if !self.playing {
            self.track = lang.t().track_hint.into();
        } else {
            self.track = lang.t().track_meta_hint.into();
        }
        if !self.loading_devices {
            self.refresh_devices();
        }
    }
}

pub(crate) fn resolve_station_selection(
    playback_station_id: Option<&str>,
    settings_station_url: Option<&str>,
    current_selected: Option<usize>,
    stations: &[crate::stations::Station],
) -> Option<usize> {
    if let Some(play_id) = playback_station_id
        && let Some(i) = stations.iter().position(|s| s.id == play_id)
    {
        return Some(i);
    }
    if let Some(url) = settings_station_url
        && let Some(i) = stations.iter().position(|s| s.url == url)
    {
        return Some(i);
    }
    if let Some(i) = current_selected {
        if i >= stations.len() {
            if stations.is_empty() { None } else { Some(0) }
        } else {
            Some(i)
        }
    } else if !stations.is_empty() {
        Some(0)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rockserver::LanguageSummary;
    use crate::stations::Station;

    fn language(code: &str, display_name: &str) -> LanguageSummary {
        LanguageSummary {
            code: code.into(),
            display_name: display_name.into(),
        }
    }

    fn test_station(id: &str, url: &str) -> Station {
        Station::from_primary(
            id.to_string(),
            id.to_string(),
            url.to_string(),
            "rock".to_string(),
            "RU".to_string(),
            128,
            "mp3".to_string(),
        )
    }

    #[test]
    fn resolve_station_selection_prioritizes_playback_station_id() {
        let stations = vec![
            test_station("st-1", "http://stream.test/1"),
            test_station("st-2", "http://stream.test/2"),
        ];

        // playback_station_id matches st-2 even if settings.station_url matches st-1
        let result = resolve_station_selection(
            Some("st-2"),
            Some("http://stream.test/1"),
            Some(0),
            &stations,
        );
        assert_eq!(result, Some(1));
    }

    #[test]
    fn resolve_station_selection_falls_back_to_settings_url() {
        let stations = vec![
            test_station("st-1", "http://stream.test/1"),
            test_station("st-2", "http://stream.test/2"),
        ];

        // playback_station_id not in list, matches by url
        let result = resolve_station_selection(
            Some("unknown"),
            Some("http://stream.test/2"),
            Some(0),
            &stations,
        );
        assert_eq!(result, Some(1));
    }

    #[test]
    fn resolve_station_selection_clamps_out_of_bounds() {
        let stations = vec![test_station("st-1", "http://stream.test/1")];

        let result = resolve_station_selection(None, None, Some(99), &stations);
        assert_eq!(result, Some(0));
    }

    #[test]
    fn resolve_station_selection_empty_list() {
        let stations = vec![];

        let result = resolve_station_selection(None, None, Some(0), &stations);
        assert_eq!(result, None);
    }

    #[test]
    fn effective_communication_language_falls_back_to_ui_then_first_published() {
        let languages = vec![language("de", "Deutsch"), language("en", "English")];
        assert_eq!(
            resolve_effective_communication_language("en", Lang::Ru, &languages, true),
            "en"
        );
        assert_eq!(
            resolve_effective_communication_language("ru", Lang::Ru, &languages, true),
            "de"
        );

        let languages = vec![language("ru", "Русский"), language("en", "English")];
        assert_eq!(
            resolve_effective_communication_language("de", Lang::En, &languages, true),
            "en"
        );
        assert_eq!(
            resolve_effective_communication_language("en", Lang::Ru, &[], false),
            "en"
        );
        assert_eq!(
            resolve_effective_communication_language("ru", Lang::Ru, &[], false),
            "ru"
        );
        assert_eq!(
            resolve_effective_communication_language("ru", Lang::Ru, &[], true),
            "en"
        );
    }

    #[test]
    fn communication_language_options_use_fallback_only_without_server_list() {
        assert_eq!(
            communication_language_options_for(&[]),
            vec![
                ("ru".to_string(), "Русский".to_string()),
                ("en".to_string(), "English".to_string()),
            ]
        );
        let languages = vec![language("en", "English"), language("ru", "Русский")];
        assert_eq!(
            communication_language_options_for(&languages),
            vec![
                ("en".to_string(), "English".to_string()),
                ("ru".to_string(), "Русский".to_string()),
            ]
        );
    }

    #[test]
    fn communication_language_codes_are_trimmed_and_lowercased() {
        assert_eq!(normalize_communication_language(" EN "), Some("en".into()));
        assert_eq!(normalize_communication_language("   "), None);
        assert_eq!(normalize_communication_language(""), None);
    }
}
