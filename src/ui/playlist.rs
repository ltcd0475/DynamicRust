#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

use super::*;
#[cfg(target_os = "windows")]
use super::{
    format_duration_buf,
    search_panel::{draw_mini_arrow_btn, format_track_meta, source_badge_color, source_short_tag},
    HitItem, WidgetAction,
};

impl UiState {
    pub(super) fn playlist_track_matches(exp: &crate::config::RecentTrack, media: &MediaInfo) -> bool {
        if let (Some(ref eid), Some(mid)) = (
            &exp.yt_video_id,
            media
                .browser_tab_hint
                .as_ref()
                .and_then(|h| h.video_id.as_ref()),
        ) {
            if !eid.is_empty() && eid == mid {
                return true;
            }
        }
        let mt_raw = media.title.trim();
        if mt_raw.is_empty() {
            return false;
        }
        let ek = Self::track_norm_key_for_playlist(&exp.title, &exp.artist);
        let mk = Self::track_norm_key_for_playlist(mt_raw, &media.artist);
        if Self::same_track_key(&ek, &mk) {
            return true;
        }
        let mt_stripped = mt_raw
            .split(" (")
            .next()
            .unwrap_or(mt_raw)
            .split(" [")
            .next()
            .unwrap_or(mt_raw)
            .split(" | ")
            .next()
            .unwrap_or(mt_raw)
            .split(" - ")
            .next()
            .unwrap_or(mt_raw)
            .trim();
        let msk = Self::track_norm_key_for_playlist(mt_stripped, &media.artist);
        if Self::same_track_key(&ek, &msk) {
            return true;
        }
        if ek.0.chars().count() >= 4
            && mk.0.chars().count() >= 4
            && (mk.0.contains(&ek.0) || ek.0.contains(&mk.0))
        {
            return ek.1.is_empty() || mk.1.is_empty() || ek.1 == mk.1 || mk.1.contains(&ek.1);
        }
        false
    }

    fn track_norm_key_for_playlist(title: &str, artist: &str) -> (String, String) {
        (
            crate::lyrics::norm_words(title),
            crate::lyrics::norm_words(artist),
        )
    }

    pub fn is_in_playlist(&self, title: &str, artist: &str, source_code: &str) -> bool {
        let k = Self::track_norm_key_for_playlist(title, artist);
        self.playlist.tracks.iter().any(|p| {
            let pk = Self::track_norm_key_for_playlist(&p.title, &p.artist);
            Self::same_track_key(&pk, &k) && (source_code.is_empty() || p.source == source_code)
        })
    }

    pub fn add_to_playlist(&mut self, track: &MusicTrack, source_code: &str) -> bool {
        let title = track.title.trim().to_string();
        if title.is_empty() {
            return false;
        }
        let artist = track.artist.trim().to_string();
        if self.is_in_playlist(&title, &artist, source_code) {
            self.search_flash_is_playlist = true;
            self.search_queued_flash_until =
                Some(Instant::now() + std::time::Duration::from_millis(1400));
            return false;
        }
        self.playlist.tracks.push(crate::config::RecentTrack {
            title,
            artist,
            duration_secs: track.duration_secs,
            spotify_id: track.spotify_id.clone(),
            yt_video_id: track.yt_video_id.clone(),
            source: source_code.to_string(),
        });
        self.search_flash_is_playlist = true;
        self.search_queued_flash_until =
            Some(Instant::now() + std::time::Duration::from_millis(1400));
        self.dirty = true;
        true
    }

    pub(super) fn adjust_shuffle_played_on_swap(&mut self, a: usize, b: usize) {
        for idx in &mut self.playlist_shuffle_played {
            if *idx == a {
                *idx = b;
            } else if *idx == b {
                *idx = a;
            }
        }
    }

    pub(super) fn adjust_shuffle_played_on_remove(&mut self, removed: usize) {
        self.playlist_shuffle_played.retain(|&i| i != removed);
        for idx in &mut self.playlist_shuffle_played {
            if *idx > removed {
                *idx -= 1;
            }
        }
    }

    pub fn start_playlist_at(
        &mut self,
        idx: usize,
        user_initiated: bool,
        push_history: bool,
        effects: &mut Vec<UiEffect>,
    ) {
        let Some(rec) = self.playlist.tracks.get(idx).cloned() else {
            return;
        };
        let target = if !rec.source.is_empty() {
            MusicTarget::from_code(&rec.source)
        } else {
            self.effective_music_target()
        };
        let target = if target == MusicTarget::Auto {
            self.effective_music_target()
        } else {
            target
        };

        if target == MusicTarget::Spotify {
            effects.push(UiEffect::MediaCmd(MediaCommand::PauseSource {
                pause_spotify: false,
                pause_browsers: true,
                clear_pin: true,
            }));
            effects.push(UiEffect::PauseBrowserExtension);
        } else {
            effects.push(UiEffect::MediaCmd(MediaCommand::PauseSource {
                pause_spotify: true,
                pause_browsers: false,
                clear_pin: true,
            }));
        }

        self.playlist_active = true;
        self.playlist_index = idx;
        self.playlist_launching_until =
            Some(Instant::now() + std::time::Duration::from_secs(10));
        self.playlist_matched_smtc = false;
        self.playlist_peak_pos_secs = 0.0;
        self.playlist_mismatch_since = None;

        if !self.playlist_shuffle_played.contains(&idx) {
            self.playlist_shuffle_played.push(idx);
        }

        if push_history && self.playlist_history.last().copied() != Some(idx) {
            self.playlist_history.push(idx);
            if self.playlist_history.len() > 32 {
                self.playlist_history.remove(0);
            }
        }

        let track = MusicTrack {
            title: rec.title,
            artist: rec.artist,
            duration_secs: rec.duration_secs,
            spotify_id: rec.spotify_id,
            yt_video_id: rec.yt_video_id,
            source: target,
        };
        self.trigger_play_music_track(track, target, true, user_initiated, effects);
    }

    pub fn advance_playlist_next(&mut self, manual_click: bool, effects: &mut Vec<UiEffect>) {
        let n = self.playlist.tracks.len();
        if n == 0 {
            self.playlist_active = false;
            self.playlist_launching_until = None;
            self.playlist_mismatch_since = None;
            self.playlist_shuffle_played.clear();
            return;
        }
        let next = if self.playlist.shuffle && n > 1 {
            if !self.playlist_shuffle_played.contains(&self.playlist_index) {
                self.playlist_shuffle_played.push(self.playlist_index);
            }
            let mut unplayed: Vec<usize> = (0..n)
                .filter(|i| *i != self.playlist_index && !self.playlist_shuffle_played.contains(i))
                .collect();
            if unplayed.is_empty() {
                if !self.playlist.loop_mode && !manual_click {
                    self.playlist_active = false;
                    self.playlist_launching_until = None;
                    self.playlist_mismatch_since = None;
                    self.playlist_shuffle_played.clear();
                    self.dirty = true;
                    return;
                }
                self.playlist_shuffle_played.clear();
                self.playlist_shuffle_played.push(self.playlist_index);
                unplayed = (0..n).filter(|&i| i != self.playlist_index).collect();
            }
            let mut rng = [0u8; 4];
            let _ = crate::spotify_auth::csprng_fill(&mut rng);
            let r = u32::from_le_bytes(rng) as usize;
            unplayed[r % unplayed.len()]
        } else if self.playlist_index + 1 < n {
            self.playlist_index + 1
        } else if self.playlist.loop_mode || manual_click {
            0
        } else {
            self.playlist_active = false;
            self.playlist_launching_until = None;
            self.playlist_mismatch_since = None;
            self.playlist_shuffle_played.clear();
            self.dirty = true;
            return;
        };
        self.playlist_last_advance_at = Some(Instant::now());
        self.start_playlist_at(next, false, true, effects);
    }

    pub fn advance_playlist_prev(&mut self, effects: &mut Vec<UiEffect>) {
        let n = self.playlist.tracks.len();
        if n == 0 {
            self.playlist_active = false;
            self.playlist_launching_until = None;
            return;
        }
        if self.display_pos_secs > 4.0 {
            effects.push(UiEffect::MediaCmd(MediaCommand::Seek(0.0)));
            self.playlist_peak_pos_secs = 0.0;
            return;
        }
        let mut prev_idx: Option<usize> = None;
        while let Some(h) = self.playlist_history.pop() {
            if h < n && h != self.playlist_index {
                prev_idx = Some(h);
                break;
            }
        }
        let prev = prev_idx.unwrap_or_else(|| (self.playlist_index + n - 1) % n);
        self.start_playlist_at(prev, false, false, effects);
    }

    pub fn take_pending_playlist_effects(&mut self) -> Vec<UiEffect> {
        std::mem::take(&mut self.pending_playlist_effects)
    }

    pub fn on_playlist_track_ended(&mut self, ended_video_id: Option<&str>) -> Vec<UiEffect> {
        let mut effects = Vec::new();
        if !self.playlist_active || self.playlist.tracks.is_empty() {
            return effects;
        }
        let Some(exp) = self.playlist.tracks.get(self.playlist_index) else {
            self.playlist_active = false;
            self.playlist_launching_until = None;
            return effects;
        };
        if exp.source == "spotify" {
            return effects;
        }
        // Ignore stale `/ended` messages from a previously active track (prevents double-skip)
        if let Some(got_vid) = ended_video_id {
            if let Some(exp_vid) = exp.yt_video_id.as_deref() {
                if !exp_vid.is_empty() && got_vid != exp_vid {
                    return effects;
                }
            }
        } else if self
            .playlist_launching_until
            .is_some_and(|t| Instant::now() + std::time::Duration::from_secs(8) < t)
        {
            return effects;
        }
        if self
            .playlist_last_advance_at
            .is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(1200))
            && !self.playlist_matched_smtc
        {
            return effects;
        }
        self.advance_playlist_next(false, &mut effects);
        effects
    }

    pub(super) fn update_playlist_on_media(
        &mut self,
        media: &MediaInfo,
        prev_dur: f64,
        track_changed: bool,
        now: Instant,
    ) {
        if !self.playlist_active {
            return;
        }
        let Some(exp) = self.playlist.tracks.get(self.playlist_index).cloned() else {
            self.playlist_active = false;
            self.playlist_launching_until = None;
            self.playlist_mismatch_since = None;
            return;
        };

        let matches_expected = Self::playlist_track_matches(&exp, media);
        let eff_dur = if media.duration_secs > 15.0 {
            media.duration_secs
        } else if exp.duration_secs > 15.0 {
            exp.duration_secs
        } else if !track_changed && prev_dur > 15.0 {
            prev_dur
        } else {
            0.0
        };
        let near_end = eff_dur > 15.0
            && self.playlist_peak_pos_secs >= (eff_dur - 6.0).max(eff_dur * 0.85);
        let in_launch_grace = self.playlist_launching_until.is_some_and(|t| now < t);

        if matches_expected {
            self.playlist_mismatch_since = None;
            if media.is_playing {
                self.playlist_matched_smtc = true;
                self.playlist_launching_until = None;
                if media.position_secs > self.playlist_peak_pos_secs
                    && (eff_dur <= 0.0 || media.position_secs <= eff_dur + 5.0)
                {
                    self.playlist_peak_pos_secs = media.position_secs;
                }
            } else if self.playlist_matched_smtc
                && !in_launch_grace
                && near_end
                && (media.position_secs <= 2.0 || media.position_secs >= eff_dur - 3.0)
            {
                let mut fx = Vec::new();
                self.advance_playlist_next(false, &mut fx);
                self.pending_playlist_effects.extend(fx);
            }
        } else if self.playlist_matched_smtc && near_end {
            let mut fx = Vec::new();
            self.advance_playlist_next(false, &mut fx);
            self.pending_playlist_effects.extend(fx);
        } else if media.has_session && media.is_playing && !in_launch_grace {
            // Tolerate brief YouTube ads (<= 60s) and transient track-switch metadata blips (< 2.5s)
            // before disarming manual playlist control.
            let is_likely_ad_or_blip = (media.duration_secs > 0.0
                && media.duration_secs <= 60.0
                && exp.source != "spotify")
                || media.title.trim().is_empty()
                || (media.has_valid_position && media.position_secs < 2.5);
            if is_likely_ad_or_blip {
                let since = *self.playlist_mismatch_since.get_or_insert(now);
                if now.duration_since(since) >= std::time::Duration::from_secs(35) {
                    self.playlist_active = false;
                    self.playlist_launching_until = None;
                    self.playlist_mismatch_since = None;
                }
            } else {
                self.playlist_active = false;
                self.playlist_launching_until = None;
                self.playlist_mismatch_since = None;
            }
        }
    }

    #[cfg(target_os = "windows")]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw_playlist_tab_section(
        &mut self,
        r: &mut NativeRenderer,
        bar_x: f32,
        bar_w: f32,
        hdr_y: f32,
        hdr_h: f32,
        s: f32,
        family: &str,
        fscale: f32,
        base_w: u16,
        crisp: bool,
        accent: Rgba,
        tp_col: Rgba,
    ) {
        let tr = i18n::tr(Lang::from_code(&self.config.language));
        let mut rx = bar_x + bar_w;
        if !self.playlist.tracks.is_empty() {
            let clr_w = (r
                .measure_text_width(tr.playlist_clear, family, 9.0 * fscale, 600)
                .ceil()
                + 8.0 * s)
                .clamp(38.0, 64.0);
            rx -= clr_w;
            let clr_rect = RectF {
                x: rx,
                y: hdr_y,
                w: clr_w,
                h: hdr_h,
            };
            let clr_hov = clr_rect.contains(self.mouse_x, self.mouse_y);
            r.draw_text(
                tr.playlist_clear,
                clr_rect.x,
                clr_rect.y,
                clr_rect.w - 2.0 * s,
                clr_rect.h,
                family,
                9.0 * fscale,
                600,
                Rgba::new(1.0, 1.0, 1.0, if clr_hov { 0.90 } else { 0.50 }),
                TextAlign::Right,
                crisp,
            );
            self.widgets.push(HitItem {
                rect: clr_rect,
                action: WidgetAction::ClearPlaylist,
            });
            rx -= 4.0 * s;
        }

        let loop_w = (r
            .measure_text_width(tr.playlist_loop, family, 9.0 * fscale, 600)
            .ceil()
            + 12.0 * s)
            .clamp(36.0, 58.0);
        rx -= loop_w;
        let loop_rect = RectF {
            x: rx,
            y: hdr_y,
            w: loop_w,
            h: hdr_h,
        };
        r.draw_glass_pill_btn(
            loop_rect.x,
            loop_rect.y,
            loop_rect.w,
            loop_rect.h,
            hdr_h * 0.5,
            loop_rect.contains(self.mouse_x, self.mouse_y),
            self.playlist.loop_mode,
            accent,
        );
        r.draw_text(
            tr.playlist_loop,
            loop_rect.x,
            loop_rect.y,
            loop_rect.w,
            loop_rect.h,
            family,
            9.0 * fscale,
            600,
            if self.playlist.loop_mode {
                accent
            } else {
                Rgba::new(1.0, 1.0, 1.0, 0.56)
            },
            TextAlign::Center,
            crisp,
        );
        self.widgets.push(HitItem {
            rect: loop_rect,
            action: WidgetAction::TogglePlaylistLoop,
        });
        rx -= 4.0 * s;

        let shuf_w = (r
            .measure_text_width(tr.playlist_shuffle, family, 9.0 * fscale, 600)
            .ceil()
            + 12.0 * s)
            .clamp(38.0, 62.0);
        rx -= shuf_w;
        let shuf_rect = RectF {
            x: rx,
            y: hdr_y,
            w: shuf_w,
            h: hdr_h,
        };
        r.draw_glass_pill_btn(
            shuf_rect.x,
            shuf_rect.y,
            shuf_rect.w,
            shuf_rect.h,
            hdr_h * 0.5,
            shuf_rect.contains(self.mouse_x, self.mouse_y),
            self.playlist.shuffle,
            accent,
        );
        r.draw_text(
            tr.playlist_shuffle,
            shuf_rect.x,
            shuf_rect.y,
            shuf_rect.w,
            shuf_rect.h,
            family,
            9.0 * fscale,
            600,
            if self.playlist.shuffle {
                accent
            } else {
                Rgba::new(1.0, 1.0, 1.0, 0.56)
            },
            TextAlign::Center,
            crisp,
        );
        self.widgets.push(HitItem {
            rect: shuf_rect,
            action: WidgetAction::TogglePlaylistShuffle,
        });

        let list_y = hdr_y + 20.0 * s;
        if self.playlist.tracks.is_empty() {
            let empty_h = 30.0 * s;
            r.fill_rounded_rect(
                bar_x,
                list_y,
                bar_w,
                empty_h,
                10.0 * s,
                Rgba::new(1.0, 1.0, 1.0, 0.05),
            );
            r.draw_text(
                tr.playlist_empty,
                bar_x + 10.0 * s,
                list_y,
                (bar_w - 20.0 * s).max(40.0),
                empty_h,
                family,
                10.4 * fscale,
                base_w,
                Rgba::new(1.0, 1.0, 1.0, 0.54),
                TextAlign::Center,
                crisp,
            );
            return;
        }

        let row_h = 29.0 * s;
        let row_gap = 3.0 * s;
        let max_scroll = self.playlist.tracks.len().saturating_sub(4);
        let scroll = self.playlist_scroll.min(max_scroll);
        let sel_pos = self.search_selected.min(self.playlist.tracks.len() - 1);

        for vis_i in 0..4usize {
            let idx = scroll + vis_i;
            let Some(rec) = self.playlist.tracks.get(idx) else {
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
            let is_playing_row = self.playlist_active && idx == self.playlist_index;
            let sel = self.search_focused && idx == sel_pos;
            let src_col = source_badge_color(&rec.source, tp_col);

            r.fill_rounded_rect(
                row_rect.x,
                row_rect.y,
                row_rect.w,
                row_rect.h,
                10.0 * s,
                if is_playing_row {
                    src_col.with_alpha(0.20)
                } else if sel {
                    accent.with_alpha(0.18)
                } else if hov {
                    Rgba::new(1.0, 1.0, 1.0, 0.13)
                } else {
                    Rgba::new(1.0, 1.0, 1.0, 0.06)
                },
            );
            if is_playing_row || sel {
                r.draw_rounded_rect(
                    row_rect.x,
                    row_rect.y,
                    row_rect.w,
                    row_rect.h,
                    10.0 * s,
                    1.0,
                    if is_playing_row {
                        src_col.with_alpha(0.62)
                    } else {
                        accent.with_alpha(0.55)
                    },
                );
            }

            let idx_txt = if is_playing_row {
                "▶".to_string()
            } else {
                format!("{}", idx + 1)
            };
            r.draw_text(
                &idx_txt,
                row_rect.x + 6.0 * s,
                row_rect.y,
                18.0 * s,
                row_h,
                family,
                9.8 * fscale,
                700,
                if is_playing_row {
                    src_col
                } else {
                    Rgba::new(1.0, 1.0, 1.0, 0.52)
                },
                TextAlign::Center,
                crisp,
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
            let right_pad = if hov {
                72.0 * s
            } else if meta_w > 0.0 {
                meta_w + 14.0 * s
            } else {
                10.0 * s
            };
            let t_x = row_rect.x + 26.0 * s;
            let t_w = (row_rect.w - 26.0 * s - right_pad).max(60.0);
            r.draw_text(
                &rec.title,
                t_x,
                row_rect.y + 2.0 * s,
                t_w,
                14.0 * s,
                family,
                10.9 * fscale,
                600,
                if is_playing_row {
                    Rgba::new(1.0, 1.0, 1.0, 0.99)
                } else {
                    Rgba::new(1.0, 1.0, 1.0, 0.95)
                },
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

            self.widgets.push(HitItem {
                rect: row_rect,
                action: WidgetAction::PlayPlaylistTrack(idx),
            });

            if hov {
                let bsz = 18.0 * s;
                let bgap = 3.0 * s;
                let rm_rect = RectF {
                    x: row_rect.x + row_rect.w - bsz - 6.0 * s,
                    y: row_rect.y + (row_h - bsz) * 0.5,
                    w: bsz,
                    h: bsz,
                };
                let dn_rect = RectF {
                    x: rm_rect.x - bsz - bgap,
                    y: rm_rect.y,
                    w: bsz,
                    h: bsz,
                };
                let up_rect = RectF {
                    x: dn_rect.x - bsz - bgap,
                    y: rm_rect.y,
                    w: bsz,
                    h: bsz,
                };

                let can_up = idx > 0;
                let can_dn = idx + 1 < self.playlist.tracks.len();
                draw_mini_arrow_btn(
                    r,
                    up_rect,
                    true,
                    can_up,
                    can_up && up_rect.contains(self.mouse_x, self.mouse_y),
                    accent,
                );
                if can_up {
                    self.widgets.push(HitItem {
                        rect: up_rect,
                        action: WidgetAction::MovePlaylistTrackUp(idx),
                    });
                }

                draw_mini_arrow_btn(
                    r,
                    dn_rect,
                    false,
                    can_dn,
                    can_dn && dn_rect.contains(self.mouse_x, self.mouse_y),
                    accent,
                );
                if can_dn {
                    self.widgets.push(HitItem {
                        rect: dn_rect,
                        action: WidgetAction::MovePlaylistTrackDown(idx),
                    });
                }

                let rm_hov = rm_rect.contains(self.mouse_x, self.mouse_y);
                r.draw_glass_circle_btn(
                    rm_rect.x + bsz * 0.5,
                    rm_rect.y + bsz * 0.5,
                    bsz * 0.5,
                    rm_hov,
                    false,
                    false,
                    Rgba::u8(248, 113, 113, 1.0),
                );
                super::draw_close_icon(
                    r,
                    rm_rect.x + bsz * 0.5,
                    rm_rect.y + bsz * 0.5,
                    Rgba::new(1.0, 1.0, 1.0, if rm_hov { 0.98 } else { 0.78 }),
                );
                self.widgets.push(HitItem {
                    rect: rm_rect,
                    action: WidgetAction::RemovePlaylistTrack(idx),
                });
            } else if !meta.is_empty() {
                r.draw_text(
                    &meta,
                    row_rect.x + row_rect.w - meta_w - 8.0 * s,
                    row_rect.y,
                    meta_w,
                    row_h,
                    family,
                    9.4 * fscale,
                    600,
                    src_col.with_alpha(0.84),
                    TextAlign::Right,
                    crisp,
                );
            }
        }
    }
}
