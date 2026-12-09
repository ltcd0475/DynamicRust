#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

use super::*;
#[cfg(target_os = "windows")]
use super::{format_duration_buf, HitItem, WidgetAction};

impl UiState {
    fn track_norm_key(title: &str, artist: &str) -> (String, String) {
        (
            crate::lyrics::norm_words(title),
            crate::lyrics::norm_words(artist),
        )
    }

    pub(super) fn same_track_key(a: &(String, String), b: &(String, String)) -> bool {
        !a.0.is_empty() && a.0 == b.0 && (a.1 == b.1 || a.1.is_empty() || b.1.is_empty())
    }

    pub fn record_recent_track(&mut self, track: &MusicTrack, source_code: &str) -> bool {
        let title = track.title.trim().to_string();
        if title.is_empty() {
            return false;
        }
        let artist = track.artist.trim().to_string();
        let new_key = Self::track_norm_key(&title, &artist);

        if let Some(first) = self.config.recent_tracks.first_mut() {
            let first_key = Self::track_norm_key(&first.title, &first.artist);
            if Self::same_track_key(&first_key, &new_key) {
                let mut changed = false;
                if first.spotify_id.is_none() && track.spotify_id.is_some() {
                    first.spotify_id = track.spotify_id.clone();
                    changed = true;
                }
                if first.yt_video_id.is_none() && track.yt_video_id.is_some() {
                    first.yt_video_id = track.yt_video_id.clone();
                    changed = true;
                }
                if first.duration_secs <= 0.0 && track.duration_secs > 0.0 {
                    first.duration_secs = track.duration_secs;
                    changed = true;
                }
                if first.source.is_empty() && !source_code.is_empty() {
                    first.source = source_code.to_string();
                    changed = true;
                }
                if first.artist.is_empty() && !artist.is_empty() {
                    first.artist = artist;
                    changed = true;
                }
                return changed;
            }
        }

        let mut sp_id = track.spotify_id.clone();
        let mut yt_id = track.yt_video_id.clone();
        let mut dur = track.duration_secs;
        let mut src = source_code.to_string();

        let mut i = 0usize;
        while i < self.config.recent_tracks.len() {
            let k = Self::track_norm_key(
                &self.config.recent_tracks[i].title,
                &self.config.recent_tracks[i].artist,
            );
            if Self::same_track_key(&k, &new_key) {
                let prev = self.config.recent_tracks.remove(i);
                if sp_id.is_none() {
                    sp_id = prev.spotify_id;
                }
                if yt_id.is_none() {
                    yt_id = prev.yt_video_id;
                }
                if dur <= 0.0 && prev.duration_secs > 0.0 {
                    dur = prev.duration_secs;
                }
                if src.is_empty() && !prev.source.is_empty() {
                    src = prev.source;
                }
            } else {
                i += 1;
            }
        }

        self.config.recent_tracks.insert(
            0,
            crate::config::RecentTrack {
                title,
                artist,
                duration_secs: dur,
                spotify_id: sp_id,
                yt_video_id: yt_id,
                source: src,
            },
        );
        self.config.recent_tracks.truncate(8);
        self.recent_scroll = 0;
        true
    }

    pub(super) fn visible_recent_indices(&self) -> Vec<usize> {
        let active_key = if self.media.has_session
            && self.media.is_playing
            && !self.media.title.trim().is_empty()
        {
            Some(Self::track_norm_key(&self.media.title, &self.media.artist))
        } else {
            None
        };
        let mut out = Vec::with_capacity(self.config.recent_tracks.len());
        for (idx, r) in self.config.recent_tracks.iter().enumerate() {
            if let Some(ref ak) = active_key {
                let rk = Self::track_norm_key(&r.title, &r.artist);
                if Self::same_track_key(&rk, ak) {
                    continue;
                }
            }
            out.push(idx);
        }
        out
    }

    pub(super) fn resolve_recent_track(
        &self,
        rec: &crate::config::RecentTrack,
    ) -> (MusicTrack, MusicTarget) {
        let track = MusicTrack {
            title: rec.title.clone(),
            artist: rec.artist.clone(),
            duration_secs: rec.duration_secs,
            spotify_id: rec.spotify_id.clone(),
            yt_video_id: rec.yt_video_id.clone(),
            source: MusicTarget::from_code(&rec.source),
        };
        let target = if MusicTarget::from_code(&self.config.search_music_target)
            == MusicTarget::Auto
            && !rec.source.is_empty()
        {
            MusicTarget::from_code(&rec.source)
        } else {
            self.effective_music_target()
        };
        (track, target)
    }

    pub(super) fn resolve_search_track_target(&self, track: &MusicTrack) -> MusicTarget {
        if MusicTarget::from_code(&self.config.search_music_target) == MusicTarget::Auto
            && track.source != MusicTarget::Auto
        {
            track.source
        } else {
            self.effective_music_target()
        }
    }

    pub(super) fn trigger_play_music_track(
        &mut self,
        track: MusicTrack,
        target: MusicTarget,
        from_playlist: bool,
        user_initiated: bool,
        effects: &mut Vec<UiEffect>,
    ) {
        if !from_playlist {
            self.playlist_active = false;
            self.playlist_launching_until = None;
            self.playlist_mismatch_since = None;
            self.playlist_shuffle_played.clear();
        }
        self.record_recent_track(&track, target.as_code());
        if user_initiated {
            self.search_query.clear();
            self.search_tracks.clear();
            self.search_selected = 0;
            self.search_scroll = 0;
            self.search_loading = false;
            self.search_focused = false;
            if !self.config.keep_expanded {
                self.expanded = false;
                self.idle_trim_at = Some(Instant::now() + std::time::Duration::from_millis(1200));
            }
            effects.push(UiEffect::SetFocusable(false));
        }
        effects.push(UiEffect::SaveConfig);
        effects.push(UiEffect::PlaySearchedTrack {
            track,
            target,
            from_playlist,
        });
        self.dirty = true;
    }

    pub fn effective_music_target(&self) -> MusicTarget {
        let tab_title = self
            .media
            .browser_tab_hint
            .as_ref()
            .map(|h| h.tab_title.as_str());
        let media_app = if self.media.has_session {
            self.media.app_name.as_str()
        } else {
            ""
        };
        let raw_id = if self.media.has_session {
            self.media.raw_app_id.as_str()
        } else {
            ""
        };
        MusicTarget::from_code(&self.config.search_music_target).resolve_effective(
            raw_id,
            media_app,
            tab_title,
            self.spotify_connected,
        )
    }

    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub fn open_music_search(&mut self) -> Vec<UiEffect> {
        let mut effects = Vec::new();
        if !cfg!(target_os = "windows") {
            return effects;
        }
        self.expanded = true;
        self.settings_open = false;
        self.audio_picker_open = false;
        self.expanded_panel = ExpandedPanel::Media;
        self.focused_field = None;
        self.search_focused = true;
        self.search_caret_phase = true;
        self.search_caret_last_flip = Instant::now();
        self.collapse_at = None;
        self.dirty = true;
        effects.push(UiEffect::SetFocusable(true));
        if self.search_query.trim().chars().count() >= 2 {
            self.emit_music_search(&mut effects);
        }
        effects
    }

    pub(super) fn emit_music_search(&mut self, effects: &mut Vec<UiEffect>) {
        if !cfg!(target_os = "windows") {
            self.search_loading = false;
            return;
        }
        let q = self.search_query.clone();
        self.search_loading = q.trim().chars().count() >= 2;
        if !self.search_loading {
            self.search_tracks.clear();
            self.search_selected = 0;
            self.search_scroll = 0;
        }
        let req_target = MusicTarget::from_code(&self.config.search_music_target);
        effects.push(UiEffect::SearchMusic {
            query: q,
            target: req_target,
        });
    }

    #[cfg(target_os = "windows")]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw_media_search_and_lists(
        &mut self,
        r: &mut NativeRenderer,
        bar_x: f32,
        bar_y: f32,
        bar_w: f32,
        s: f32,
        family: &str,
        fscale: f32,
        base_w: u16,
        crisp: bool,
        accent: Rgba,
    ) {
        let tr = i18n::tr(Lang::from_code(&self.config.language));
        let bar_h = 28.0 * s;
        let bar_rect = RectF {
            x: bar_x,
            y: bar_y,
            w: bar_w,
            h: bar_h,
        };
        let bar_hov = bar_rect.contains(self.mouse_x, self.mouse_y);
        r.fill_rounded_rect(
            bar_rect.x,
            bar_rect.y,
            bar_rect.w,
            bar_rect.h,
            bar_h * 0.5,
            if self.search_focused {
                Rgba::new(1.0, 1.0, 1.0, 0.14)
            } else {
                Rgba::new(1.0, 1.0, 1.0, if bar_hov { 0.12 } else { 0.08 })
            },
        );
        r.draw_rounded_rect(
            bar_rect.x,
            bar_rect.y,
            bar_rect.w,
            bar_rect.h,
            bar_h * 0.5,
            if self.search_focused { 1.2 } else { 1.0 },
            if self.search_focused {
                accent.with_alpha(0.86)
            } else {
                Rgba::new(1.0, 1.0, 1.0, if bar_hov { 0.30 } else { 0.18 })
            },
        );
        self.widgets.push(HitItem {
            rect: bar_rect,
            action: WidgetAction::FocusSearchBar,
        });

        draw_search_icon(
            r,
            bar_x + 15.0 * s,
            bar_y + bar_h * 0.5,
            if self.search_focused {
                accent
            } else {
                Rgba::new(1.0, 1.0, 1.0, 0.72)
            },
        );

        let eff_target = self.effective_music_target();
        let target_lbl = MusicTarget::from_code(&self.config.search_music_target).badge_label(eff_target);
        let tp_w = (r.measure_text_width(target_lbl, family, 9.8 * fscale, 700).ceil() + 16.0)
            .clamp(52.0, 110.0);
        let tp_h = 20.0 * s;
        let tp_rect = RectF {
            x: bar_x + bar_w - tp_w - 4.0 * s,
            y: bar_y + (bar_h - tp_h) * 0.5,
            w: tp_w,
            h: tp_h,
        };
        let tp_hov = tp_rect.contains(self.mouse_x, self.mouse_y);
        let tp_col = match eff_target {
            MusicTarget::Spotify => Rgba::u8(30, 215, 96, 1.0),
            MusicTarget::YouTubeMusic | MusicTarget::YouTube => Rgba::u8(251, 113, 133, 1.0),
            MusicTarget::Auto => accent,
        };
        r.draw_glass_pill_btn(
            tp_rect.x,
            tp_rect.y,
            tp_rect.w,
            tp_rect.h,
            tp_h * 0.5,
            tp_hov,
            self.search_focused,
            tp_col,
        );
        r.draw_text(
            target_lbl,
            tp_rect.x,
            tp_rect.y,
            tp_rect.w,
            tp_h,
            family,
            9.8 * fscale,
            700,
            tp_col,
            TextAlign::Center,
            crisp,
        );
        self.widgets.push(HitItem {
            rect: tp_rect,
            action: WidgetAction::CycleSearchTarget,
        });

        let mut right_limit = tp_rect.x - 4.0 * s;
        if !self.search_query.is_empty() {
            let clr_sz = 18.0 * s;
            let clr_rect = RectF {
                x: right_limit - clr_sz,
                y: bar_y + (bar_h - clr_sz) * 0.5,
                w: clr_sz,
                h: clr_sz,
            };
            let clr_hov = clr_rect.contains(self.mouse_x, self.mouse_y);
            r.draw_glass_circle_btn(
                clr_rect.x + clr_sz * 0.5,
                clr_rect.y + clr_sz * 0.5,
                clr_sz * 0.5,
                clr_hov,
                false,
                false,
                accent,
            );
            super::draw_close_icon(
                r,
                clr_rect.x + clr_sz * 0.5,
                clr_rect.y + clr_sz * 0.5,
                Rgba::new(1.0, 1.0, 1.0, 0.85),
            );
            self.widgets.push(HitItem {
                rect: clr_rect,
                action: WidgetAction::ClearSearchQuery,
            });
            right_limit = clr_rect.x - 4.0 * s;
        }

        let txt_x = bar_x + 28.0 * s;
        let txt_w = (right_limit - txt_x - 4.0 * s).max(40.0);
        let queued_flash = self
            .search_queued_flash_until
            .is_some_and(|t| Instant::now() < t);
        let blink = self.search_caret_phase;

        r.push_rect_clip(txt_x, bar_y, txt_w, bar_h);
        if queued_flash && self.search_query.is_empty() {
            let msg = format!(
                "✓ {}",
                if self.search_flash_is_playlist {
                    tr.playlist_added
                } else {
                    tr.search_queued
                }
            );
            r.draw_text(
                &msg,
                txt_x,
                bar_y,
                txt_w,
                bar_h,
                family,
                11.2 * fscale,
                600,
                Rgba::u8(52, 211, 153, 0.96),
                TextAlign::Left,
                crisp,
            );
        } else if !self.search_query.is_empty() || self.search_focused {
            let disp = if self.search_focused && blink {
                format!("{}|", self.search_query)
            } else {
                self.search_query.clone()
            };
            if self.search_query.is_empty() {
                let ph = if self.search_focused && blink {
                    format!("| {}", tr.search_placeholder)
                } else {
                    tr.search_placeholder.to_string()
                };
                r.draw_text(
                    &ph,
                    txt_x,
                    bar_y,
                    txt_w,
                    bar_h,
                    family,
                    11.2 * fscale,
                    base_w,
                    Rgba::new(1.0, 1.0, 1.0, 0.52),
                    TextAlign::Left,
                    crisp,
                );
            } else {
                let mw = r.measure_text_width(&disp, family, 11.4 * fscale, base_w);
                let align = if mw > txt_w {
                    TextAlign::Right
                } else {
                    TextAlign::Left
                };
                r.draw_text(
                    &disp,
                    txt_x,
                    bar_y,
                    txt_w,
                    bar_h,
                    family,
                    11.4 * fscale,
                    base_w,
                    Rgba::new(1.0, 1.0, 1.0, 0.96),
                    align,
                    crisp,
                );
            }
        } else {
            let hk_hint = match self.config.search_hotkey.as_str() {
                "alt+shift+space" => " (Alt+Shift+Space)",
                "alt+space" => " (Alt+Space)",
                "alt+s" => " (Alt+S)",
                "ctrl+space" => " (Ctrl+Space)",
                _ => "",
            };
            let ph = format!("{}{}", tr.search_placeholder, hk_hint);
            r.draw_text(
                &ph,
                txt_x,
                bar_y,
                txt_w,
                bar_h,
                family,
                11.2 * fscale,
                base_w,
                Rgba::new(1.0, 1.0, 1.0, 0.56),
                TextAlign::Left,
                crisp,
            );
        }
        r.pop_rect_clip();

        // Live track search dropdown
        if self.search_focused && !self.search_query.trim().is_empty() {
            let list_y = bar_y + bar_h + 5.0 * s;
            if self.search_tracks.is_empty() {
                let st_h = 30.0 * s;
                r.fill_rounded_rect(
                    bar_x,
                    list_y,
                    bar_w,
                    st_h,
                    11.0 * s,
                    Rgba::new(1.0, 1.0, 1.0, 0.06),
                );
                let st_txt = if self.search_loading {
                    tr.search_searching
                } else if self.search_query.trim().chars().count() < 2 {
                    tr.search_placeholder
                } else {
                    tr.search_no_results
                };
                r.draw_text(
                    st_txt,
                    bar_x + 12.0,
                    list_y,
                    (bar_w - 24.0).max(40.0),
                    st_h,
                    family,
                    11.0 * fscale,
                    base_w,
                    if self.search_loading {
                        accent.with_alpha(0.92)
                    } else {
                        Rgba::new(1.0, 1.0, 1.0, 0.62)
                    },
                    TextAlign::Center,
                    crisp,
                );
            } else {
                let row_h = 30.0 * s;
                let row_gap = 3.0 * s;
                let max_scroll = self.search_tracks.len().saturating_sub(4);
                let scroll = self.search_scroll.min(max_scroll);
                for vis_i in 0..4usize {
                    let idx = scroll + vis_i;
                    let Some(track) = self.search_tracks.get(idx) else {
                        break;
                    };
                    let ry = list_y + vis_i as f32 * (row_h + row_gap);
                    let row_rect = RectF {
                        x: bar_x,
                        y: ry,
                        w: bar_w,
                        h: row_h,
                    };
                    let hov = row_rect.contains(self.mouse_x, self.mouse_y);
                    let sel = idx == self.search_selected;
                    let row_target = self.resolve_search_track_target(track);
                    let row_col = source_badge_color(row_target.as_code(), tp_col);
                    r.fill_rounded_rect(
                        row_rect.x,
                        row_rect.y,
                        row_rect.w,
                        row_rect.h,
                        10.0 * s,
                        if sel {
                            accent.with_alpha(0.20)
                        } else if hov {
                            Rgba::new(1.0, 1.0, 1.0, 0.13)
                        } else {
                            Rgba::new(1.0, 1.0, 1.0, 0.06)
                        },
                    );
                    if sel {
                        r.draw_rounded_rect(
                            row_rect.x,
                            row_rect.y,
                            row_rect.w,
                            row_rect.h,
                            10.0 * s,
                            1.0,
                            accent.with_alpha(0.55),
                        );
                    }
                    super::draw_music_icon(
                        r,
                        row_rect.x + 14.0 * s,
                        row_rect.y + row_h * 0.5,
                        8.5 * s,
                        row_col,
                    );

                    let src_tag = source_short_tag(row_target.as_code());
                    let mut dur_buf = [0u8; 16];
                    let dur_s = if track.duration_secs > 0.0 {
                        format_duration_buf(track.duration_secs, &mut dur_buf)
                    } else {
                        ""
                    };
                    let meta = format_track_meta(src_tag, dur_s);
                    let meta_w = if meta.is_empty() {
                        0.0
                    } else {
                        r.measure_text_width(&meta, family, 9.5 * fscale, base_w)
                            .ceil()
                            + 6.0 * s
                    };
                    let btn_space = 26.0 * s;
                    let right_pad = btn_space + meta_w + 6.0 * s;
                    let t_x = row_rect.x + 28.0 * s;
                    let t_w = (row_rect.w - 28.0 * s - right_pad).max(60.0);
                    r.draw_text(
                        &track.title,
                        t_x,
                        row_rect.y + 2.0 * s,
                        t_w,
                        14.5 * s,
                        family,
                        11.2 * fscale,
                        600,
                        Rgba::new(1.0, 1.0, 1.0, 0.96),
                        TextAlign::Left,
                        crisp,
                    );
                    r.draw_text(
                        &track.artist,
                        t_x,
                        row_rect.y + 15.5 * s,
                        t_w,
                        12.5 * s,
                        family,
                        9.6 * fscale,
                        base_w,
                        Rgba::new(1.0, 1.0, 1.0, 0.64),
                        TextAlign::Left,
                        crisp,
                    );
                    if !meta.is_empty() {
                        r.draw_text(
                            &meta,
                            row_rect.x + row_rect.w - btn_space - meta_w - 4.0 * s,
                            row_rect.y,
                            meta_w,
                            row_h,
                            family,
                            9.5 * fscale,
                            600,
                            row_col.with_alpha(0.88),
                            TextAlign::Right,
                            crisp,
                        );
                    }
                    self.widgets.push(HitItem {
                        rect: row_rect,
                        action: WidgetAction::PlaySearchTrack(idx),
                    });

                    let add_sz = 19.0 * s;
                    let add_rect = RectF {
                        x: row_rect.x + row_rect.w - add_sz - 6.0 * s,
                        y: row_rect.y + (row_h - add_sz) * 0.5,
                        w: add_sz,
                        h: add_sz,
                    };
                    let added = self.is_in_playlist(
                        &track.title,
                        &track.artist,
                        row_target.as_code(),
                    );
                    draw_add_or_check_btn(
                        r,
                        add_rect,
                        add_rect.contains(self.mouse_x, self.mouse_y),
                        added,
                        row_col,
                    );
                    self.widgets.push(HitItem {
                        rect: add_rect,
                        action: WidgetAction::AddSearchTrackToPlaylist(idx),
                    });
                }
            }
        } else {
            let vis_recent = self.visible_recent_indices();
            let show_tabs = !vis_recent.is_empty()
                || !self.playlist.tracks.is_empty()
                || self.bottom_list_tab == BottomListTab::Playlist;
            if show_tabs {
                let hdr_y = bar_y + bar_h + 4.0 * s;
                let hdr_h = 17.0 * s;

                let rec_w = (r
                    .measure_text_width(tr.recent_header, family, 9.2 * fscale, 700)
                    .ceil()
                    + 14.0 * s)
                    .clamp(64.0, 128.0);
                let rec_tab_rect = RectF {
                    x: bar_x,
                    y: hdr_y,
                    w: rec_w,
                    h: hdr_h,
                };
                let rec_act = self.bottom_list_tab == BottomListTab::Recent;
                let rec_hov = rec_tab_rect.contains(self.mouse_x, self.mouse_y);
                r.draw_glass_pill_btn(
                    rec_tab_rect.x,
                    rec_tab_rect.y,
                    rec_tab_rect.w,
                    rec_tab_rect.h,
                    hdr_h * 0.5,
                    rec_hov,
                    rec_act,
                    accent,
                );
                r.draw_text(
                    tr.recent_header,
                    rec_tab_rect.x,
                    rec_tab_rect.y,
                    rec_tab_rect.w,
                    rec_tab_rect.h,
                    family,
                    9.2 * fscale,
                    700,
                    if rec_act {
                        accent
                    } else {
                        Rgba::new(1.0, 1.0, 1.0, if rec_hov { 0.86 } else { 0.56 })
                    },
                    TextAlign::Center,
                    crisp,
                );
                self.widgets.push(HitItem {
                    rect: rec_tab_rect,
                    action: WidgetAction::SetBottomListTab(BottomListTab::Recent),
                });

                let pl_label = if self.playlist_active {
                    format!("● {} ({})", tr.playlist_tab, self.playlist.tracks.len())
                } else {
                    format!("{} ({})", tr.playlist_tab, self.playlist.tracks.len())
                };
                let pl_w = (r
                    .measure_text_width(&pl_label, family, 9.2 * fscale, 700)
                    .ceil()
                    + 14.0 * s)
                    .clamp(68.0, 134.0);
                let pl_tab_rect = RectF {
                    x: rec_tab_rect.x + rec_tab_rect.w + 4.0 * s,
                    y: hdr_y,
                    w: pl_w,
                    h: hdr_h,
                };
                let pl_act = self.bottom_list_tab == BottomListTab::Playlist;
                let pl_hov = pl_tab_rect.contains(self.mouse_x, self.mouse_y);
                let pl_col = if self.playlist_active {
                    Rgba::u8(52, 211, 153, 1.0)
                } else {
                    accent
                };
                r.draw_glass_pill_btn(
                    pl_tab_rect.x,
                    pl_tab_rect.y,
                    pl_tab_rect.w,
                    pl_tab_rect.h,
                    hdr_h * 0.5,
                    pl_hov,
                    pl_act,
                    pl_col,
                );
                r.draw_text(
                    &pl_label,
                    pl_tab_rect.x,
                    pl_tab_rect.y,
                    pl_tab_rect.w,
                    pl_tab_rect.h,
                    family,
                    9.2 * fscale,
                    700,
                    if pl_act || self.playlist_active {
                        pl_col
                    } else {
                        Rgba::new(1.0, 1.0, 1.0, if pl_hov { 0.86 } else { 0.56 })
                    },
                    TextAlign::Center,
                    crisp,
                );
                self.widgets.push(HitItem {
                    rect: pl_tab_rect,
                    action: WidgetAction::SetBottomListTab(BottomListTab::Playlist),
                });

                match self.bottom_list_tab {
                    BottomListTab::Recent => {
                        if !vis_recent.is_empty() {
                            let clr_recent_rect = RectF {
                                x: bar_x + bar_w - 44.0 * s,
                                y: hdr_y,
                                w: 44.0 * s,
                                h: hdr_h,
                            };
                            let clr_hov = clr_recent_rect.contains(self.mouse_x, self.mouse_y);
                            r.draw_text(
                                tr.recent_clear,
                                clr_recent_rect.x,
                                clr_recent_rect.y,
                                clr_recent_rect.w - 4.0 * s,
                                clr_recent_rect.h,
                                family,
                                9.2 * fscale,
                                600,
                                Rgba::new(1.0, 1.0, 1.0, if clr_hov { 0.90 } else { 0.50 }),
                                TextAlign::Right,
                                crisp,
                            );
                            self.widgets.push(HitItem {
                                rect: clr_recent_rect,
                                action: WidgetAction::ClearRecentTracks,
                            });

                            let list_y = hdr_y + 20.0 * s;
                            let row_h = 29.0 * s;
                            let row_gap = 3.0 * s;
                            let max_scroll = vis_recent.len().saturating_sub(3);
                            let scroll = self.recent_scroll.min(max_scroll);
                            let sel_pos = self.search_selected.min(vis_recent.len() - 1);

                            for vis_i in 0..3usize {
                                let Some(&real_idx) = vis_recent.get(scroll + vis_i) else {
                                    break;
                                };
                                let rec = &self.config.recent_tracks[real_idx];
                                let ry = list_y + vis_i as f32 * (row_h + row_gap);
                                let row_rect = RectF {
                                    x: bar_x,
                                    y: ry,
                                    w: bar_w,
                                    h: row_h,
                                };
                                let hov = row_rect.contains(self.mouse_x, self.mouse_y);
                                let sel = self.search_focused && (scroll + vis_i) == sel_pos;
                                r.fill_rounded_rect(
                                    row_rect.x,
                                    row_rect.y,
                                    row_rect.w,
                                    row_rect.h,
                                    10.0 * s,
                                    if sel {
                                        accent.with_alpha(0.20)
                                    } else if hov {
                                        Rgba::new(1.0, 1.0, 1.0, 0.13)
                                    } else {
                                        Rgba::new(1.0, 1.0, 1.0, 0.06)
                                    },
                                );
                                if sel {
                                    r.draw_rounded_rect(
                                        row_rect.x,
                                        row_rect.y,
                                        row_rect.w,
                                        row_rect.h,
                                        10.0 * s,
                                        1.0,
                                        accent.with_alpha(0.55),
                                    );
                                }
                                let icon_col = source_badge_color(&rec.source, tp_col);
                                super::draw_music_icon(
                                    r,
                                    row_rect.x + 14.0 * s,
                                    row_rect.y + row_h * 0.5,
                                    8.5 * s,
                                    icon_col,
                                );

                                let src_tag = source_short_tag(&rec.source);
                                let mut dur_buf = [0u8; 16];
                                let dur_s = if rec.duration_secs > 0.0 {
                                    format_duration_buf(rec.duration_secs, &mut dur_buf)
                                } else {
                                    ""
                                };
                                let meta = format_track_meta(src_tag, dur_s);
                                let meta_w = if meta.is_empty() {
                                    0.0
                                } else {
                                    r.measure_text_width(&meta, family, 9.4 * fscale, base_w)
                                        .ceil()
                                        + 6.0 * s
                                };
                                let btn_space = 25.0 * s;
                                let right_pad = btn_space + meta_w + 6.0 * s;
                                let t_x = row_rect.x + 28.0 * s;
                                let t_w = (row_rect.w - 28.0 * s - right_pad).max(60.0);
                                r.draw_text(
                                    &rec.title,
                                    t_x,
                                    row_rect.y + 2.0 * s,
                                    t_w,
                                    14.0 * s,
                                    family,
                                    10.9 * fscale,
                                    600,
                                    Rgba::new(1.0, 1.0, 1.0, 0.95),
                                    TextAlign::Left,
                                    crisp,
                                );
                                r.draw_text(
                                    &rec.artist,
                                    t_x,
                                    row_rect.y + 15.0 * s,
                                    t_w,
                                    12.0 * s,
                                    family,
                                    9.4 * fscale,
                                    base_w,
                                    Rgba::new(1.0, 1.0, 1.0, 0.62),
                                    TextAlign::Left,
                                    crisp,
                                );
                                if !meta.is_empty() {
                                    r.draw_text(
                                        &meta,
                                        row_rect.x + row_rect.w - btn_space - meta_w - 4.0 * s,
                                        row_rect.y,
                                        meta_w,
                                        row_h,
                                        family,
                                        9.4 * fscale,
                                        base_w,
                                        Rgba::new(1.0, 1.0, 1.0, 0.56),
                                        TextAlign::Right,
                                        crisp,
                                    );
                                }
                                self.widgets.push(HitItem {
                                    rect: row_rect,
                                    action: WidgetAction::PlayRecentTrack(real_idx),
                                });

                                let add_sz = 18.0 * s;
                                let add_rect = RectF {
                                    x: row_rect.x + row_rect.w - add_sz - 6.0 * s,
                                    y: row_rect.y + (row_h - add_sz) * 0.5,
                                    w: add_sz,
                                    h: add_sz,
                                };
                                let (_, rec_target) = self.resolve_recent_track(rec);
                                let added = self.is_in_playlist(
                                    &rec.title,
                                    &rec.artist,
                                    rec_target.as_code(),
                                );
                                draw_add_or_check_btn(
                                    r,
                                    add_rect,
                                    add_rect.contains(self.mouse_x, self.mouse_y),
                                    added,
                                    icon_col,
                                );
                                self.widgets.push(HitItem {
                                    rect: add_rect,
                                    action: WidgetAction::AddRecentTrackToPlaylist(real_idx),
                                });
                            }
                        }
                    }
                    BottomListTab::Playlist => {
                        self.draw_playlist_tab_section(
                            r, bar_x, bar_w, hdr_y, hdr_h, s, family, fscale, base_w, crisp,
                            accent, tp_col,
                        );
                    }
                }
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn draw_search_icon(r: &NativeRenderer, cx: f32, cy: f32, color: Rgba) {
    r.draw_circle(cx - 1.4, cy - 1.4, 4.1, 1.5, color);
    r.draw_line(cx + 1.6, cy + 1.6, cx + 4.8, cy + 4.8, 1.6, color);
}

#[cfg(target_os = "windows")]
pub(super) fn source_badge_color(code: &str, fallback: Rgba) -> Rgba {
    match code {
        "spotify" => Rgba::u8(30, 215, 96, 1.0),
        "ytm" | "youtube" => Rgba::u8(251, 113, 133, 1.0),
        _ => fallback,
    }
}

#[cfg(target_os = "windows")]
pub(super) fn source_short_tag(code: &str) -> &'static str {
    match code {
        "spotify" => "Spotify",
        "ytm" => "YTM",
        "youtube" => "YT",
        _ => "",
    }
}

#[cfg(target_os = "windows")]
pub(super) fn format_track_meta(src_tag: &str, dur_s: &str) -> String {
    match (src_tag.is_empty(), dur_s.is_empty()) {
        (false, false) => format!("{src_tag} · {dur_s}"),
        (false, true) => src_tag.to_string(),
        (true, false) => dur_s.to_string(),
        (true, true) => String::new(),
    }
}

#[cfg(target_os = "windows")]
fn draw_add_or_check_btn(
    r: &mut NativeRenderer,
    rect: RectF,
    hov: bool,
    added: bool,
    accent: Rgba,
) {
    let cx = rect.x + rect.w * 0.5;
    let cy = rect.y + rect.h * 0.5;
    let rad = rect.w * 0.5;
    let col = if added {
        Rgba::u8(52, 211, 153, 1.0)
    } else {
        accent
    };
    r.draw_glass_circle_btn(cx, cy, rad, hov, added, false, col);
    if added {
        super::draw_check_icon(r, cx, cy, Rgba::new(1.0, 1.0, 1.0, 0.96));
    } else {
        let fg = Rgba::new(1.0, 1.0, 1.0, if hov { 0.98 } else { 0.84 });
        r.draw_line(cx - 3.4, cy, cx + 3.4, cy, 1.5, fg);
        r.draw_line(cx, cy - 3.4, cx, cy + 3.4, 1.5, fg);
    }
}

#[cfg(target_os = "windows")]
pub(super) fn draw_mini_arrow_btn(
    r: &mut NativeRenderer,
    rect: RectF,
    up: bool,
    enabled: bool,
    hov: bool,
    accent: Rgba,
) {
    let cx = rect.x + rect.w * 0.5;
    let cy = rect.y + rect.h * 0.5;
    let rad = rect.w * 0.5;
    r.draw_glass_circle_btn(cx, cy, rad, hov, false, false, accent);
    let fg = Rgba::new(
        1.0,
        1.0,
        1.0,
        if !enabled {
            0.25
        } else if hov {
            0.98
        } else {
            0.80
        },
    );
    if up {
        r.draw_line(cx - 3.0, cy + 1.5, cx, cy - 1.8, 1.5, fg);
        r.draw_line(cx, cy - 1.8, cx + 3.0, cy + 1.5, 1.5, fg);
    } else {
        r.draw_line(cx - 3.0, cy - 1.5, cx, cy + 1.8, 1.5, fg);
        r.draw_line(cx, cy + 1.8, cx + 3.0, cy - 1.5, 1.5, fg);
    }
}
