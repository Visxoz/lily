//! Chooses between the Premium and the free stream for a track; what the
//! Premium path keeps across songs is in `premium_state`.

use std::{future::Future, rc::Rc, sync::Arc, time::Instant};

use super::premium_state::{
    PREMIUM_NO, PREMIUM_YES, PremiumShared, premium_dry_run, premium_player,
};
use crate::app::App;
use crate::{
    api::{self, Api},
    audio::{Input, Opening, Refresh, Source, StreamSpec},
    audio_cache::AudioCache,
    http::FetchError,
    platform::network,
    settings::Quality,
    streams::{self, ResolvedStream, premium},
};

/// The web client's stream for `video_id` through the Premium path's
/// solver, preparing the player first: a Premium one, or with `any_format`
/// the best there is.
async fn solved_stream(
    shared: &Arc<PremiumShared>,
    video_id: &str,
    cookie: &str,
    visitor: &str,
    any_format: bool,
    max_kbps: Option<u64>,
) -> Result<ResolvedStream, FetchError> {
    let player = premium_player(shared).await?;
    match premium::resolve(
        video_id,
        Some(cookie),
        visitor,
        &player,
        any_format,
        max_kbps,
        false,
    )
    .await?
    {
        premium::Outcome::Stream(stream) => Ok(stream),
        premium::Outcome::NoPremiumFormats => Err("no Premium formats".into()),
    }
}

/// The best stream the web client has, through the Premium path's solver,
/// for when no client hands out plain URLs.
async fn web_fallback(
    shared: &Arc<PremiumShared>,
    video_id: &str,
    cookie: &str,
    visitor: &str,
    max_kbps: Option<u64>,
) -> Result<ResolvedStream, FetchError> {
    let stream = solved_stream(shared, video_id, cookie, visitor, true, max_kbps).await?;
    premium::diag(format!(
        "{video_id}: no client gave a plain URL; playing through the web client"
    ));
    Ok(stream)
}

fn source(stream: ResolvedStream) -> Source {
    Source {
        url: stream.url,
        size: stream.size,
        headers: stream.headers,
        head: stream.head.get().cloned().unwrap_or_default(),
    }
}

/// What a track's stream is resolved with, read from the app's state on the
/// UI thread so the resolving can run, and run again, off it.
struct Resolver {
    api: Api,
    premium: Arc<PremiumShared>,
    video_id: String,
    want_premium: bool,
    /// As asked for as it was made, metered or not.
    quality: Quality,
    /// Opening a song again after its connection dropped, whose failures
    /// say nothing about Premium.
    reopening: bool,
    /// Its play goes to the account's history, as `record_play` decides.
    reports_play: bool,
    /// A song the pointer rests on, which may never play, so its answer says
    /// nothing of the account; a run of hovered uploads would read as no Premium.
    guess: bool,
    /// The account's own upload, which only its signed-in web client plays.
    upload: bool,
}

impl Resolver {
    /// Premium when the account has it, else the free stream; with whether the
    /// Premium path settled it, as a copy kept otherwise is asked for again.
    /// A song refused lately fails at once.
    async fn resolve(&self) -> Result<(ResolvedStream, bool), FetchError> {
        let Self {
            api,
            premium,
            video_id,
            want_premium,
            reopening,
            reports_play,
            guess,
            ..
        } = self;
        let video_id = video_id.as_str();
        if !api::is_video_id(video_id) {
            return Err("not a YouTube song".into());
        }
        if self.upload {
            // Settled by the Premium path, so a copy kept counts as its.
            return Ok((self.uploaded().await?, true));
        }
        let counts = !guess;
        let epoch = streams::refusal(video_id)?;
        let started = Instant::now();
        let visitor = api.visitor_data(false).await?;
        let cookie = api.cookie().filter(|_| *want_premium);
        let mut settled = false;
        let mut web_refused = false;
        if let Some(cookie) = cookie.as_deref().filter(|_| !premium.skipped()) {
            match premium_player(premium).await {
                Ok(player) => {
                    // A known Premium account plays a non-Premium song from this
                    // answer, saving the free clients; an unknown one counts a miss.
                    let known = premium.status() == PREMIUM_YES;
                    match premium::resolve(
                        video_id,
                        Some(cookie),
                        &visitor,
                        &player,
                        known,
                        None,
                        // A reopened song's play was reported already, and a
                        // brand channel's or another login's play must be
                        // reported as it, not as this request asked.
                        *reports_play && counts && !reopening && api.signs_in_as_primary(),
                    )
                    .await
                    {
                        Ok(premium::Outcome::Stream(stream)) => {
                            if counts {
                                if stream.premium {
                                    premium.record_premium();
                                } else {
                                    premium.record_miss();
                                }
                            }
                            log::info!(
                                "{video_id}: {} stream resolved in {} ms",
                                if stream.premium { "Premium" } else { "web" },
                                started.elapsed().as_millis()
                            );
                            return Ok((stream, true));
                        }
                        Ok(premium::Outcome::NoPremiumFormats) => {
                            if counts {
                                premium.record_miss();
                            }
                            settled = true;
                        }
                        // Offline: don't poison Premium or wait on the free clients.
                        Err(e) if e.offline => return Err(e),
                        // The song's fault, not the account's or the player's.
                        Err(e) if e.lasting => {
                            premium::diag(format!("{video_id}: Premium path refused it: {e}"));
                            web_refused = true;
                        }
                        Err(e) => {
                            premium::diag(format!(
                                "{video_id}: Premium path failed, using the free stream: {e}"
                            ));
                            if counts && !reopening {
                                premium.record_error();
                            }
                        }
                    }
                }
                Err(e) => premium::diag(format!("could not prepare the player: {e}")),
            }
        } else if let Some(cookie) = cookie.filter(|_| counts && premium.take_recheck()) {
            // Checked off the playback path: this song plays the free
            // stream at once, and the next one gets Premium if it is back.
            let premium = Arc::clone(premium);
            let (video_id, visitor) = (video_id.to_owned(), visitor.clone());
            tokio::spawn(async move {
                let Ok(player) = premium_player(&premium).await else {
                    return;
                };
                match premium::resolve(
                    &video_id,
                    Some(&cookie),
                    &visitor,
                    &player,
                    false,
                    None,
                    false,
                )
                .await
                {
                    Ok(premium::Outcome::Stream(_)) => premium.record_premium(),
                    Ok(premium::Outcome::NoPremiumFormats) => premium.record_miss(),
                    Err(e) => premium::diag(format!("{video_id}: Premium check failed: {e}")),
                }
            });
        } else if !want_premium
            && premium_dry_run()
            && let Ok(player) = premium_player(premium).await
        {
            // Times the Premium path without an account; the result is
            // discarded as YouTube won't serve it anonymously.
            let dry = Instant::now();
            let result =
                premium::resolve(video_id, None, &visitor, &player, false, None, false).await;
            premium::diag(format!(
                "{video_id}: dry run {} in {} ms",
                if result.is_ok() { "resolved" } else { "failed" },
                dry.elapsed().as_millis()
            ));
        }
        let result = self.free(&visitor, None, !web_refused).await;
        if let Err(e) = &result
            && e.lasting
        {
            streams::refuse(video_id, &e.message, epoch);
        }
        Ok((result?, settled))
    }

    /// The stream to download. Counts nothing towards the Premium state, as
    /// a playlist of music videos or uploads would read as a lapsed account.
    async fn for_keeping(&self) -> Result<ResolvedStream, String> {
        let video_id = self.video_id.as_str();
        if !api::is_video_id(video_id) {
            return Err("not a YouTube song".into());
        }
        if self.upload {
            return self.uploaded().await.map_err(Into::into);
        }
        let visitor = self.api.visitor_data(false).await?;
        let cookie = self
            .api
            .cookie()
            .filter(|_| self.want_premium && !self.premium.skipped());
        if let Some(cookie) = cookie
            && let Ok(stream) =
                solved_stream(&self.premium, video_id, &cookie, &visitor, false, None).await
        {
            return Ok(stream);
        }
        self.free(&visitor, None, true).await.map_err(Into::into)
    }

    /// A fresh URL for the same file. A free stream, web-client ones too, is
    /// asked of the plain-URL clients in format `itag`, so one googlevideo
    /// refuses still plays. Counts nothing towards the Premium counters, as
    /// the song already counted, but has the player checked sooner.
    async fn refresh(&self, was_premium: bool, itag: u32) -> Result<ResolvedStream, String> {
        let video_id = self.video_id.as_str();
        premium::diag(format!(
            "{video_id}: stream refused partway; asking for a fresh URL"
        ));
        if self.upload {
            // Its URLs are solved by the Premium path's player too.
            self.premium.suspect_player();
            return self.uploaded().await.map_err(Into::into);
        }
        let visitor = self.api.visitor_data(false).await?;
        if !was_premium {
            return self
                .free(&visitor, Some(itag), true)
                .await
                .map_err(Into::into);
        }
        self.premium.suspect_player();
        let cookie = self.api.cookie().ok_or("signed out")?;
        solved_stream(&self.premium, video_id, &cookie, &visitor, false, None)
            .await
            .map_err(Into::into)
    }

    /// An upload's best stream at the quality asked, from the signed-in web
    /// client, as no other plays it; counted nowhere, as it says nothing
    /// about Premium or the song.
    async fn uploaded(&self) -> Result<ResolvedStream, FetchError> {
        let cookie = self.api.cookie().ok_or("Sign in to play your uploads")?;
        let visitor = self.api.visitor_data(false).await?;
        let (id, max_kbps) = (self.video_id.as_str(), self.quality.max_kbps());
        let stream = solved_stream(&self.premium, id, &cookie, &visitor, true, max_kbps).await?;
        Ok(ResolvedStream {
            premium: false,
            ..stream
        })
    }

    /// The first plain-URL client to answer (at `itag`, if given), then,
    /// signed in and with `ask_web`, the web client.
    async fn free(
        &self,
        visitor: &str,
        itag: Option<u32>,
        ask_web: bool,
    ) -> Result<ResolvedStream, FetchError> {
        let Self {
            api,
            premium,
            video_id,
            quality,
            ..
        } = self;
        let (video_id, max_kbps) = (video_id.as_str(), quality.max_kbps());
        let free = Instant::now();
        let result = match streams::resolve(video_id, visitor, max_kbps, itag).await {
            Ok(stream) => Ok(stream),
            // A fresh visitor ID helps neither offline nor a song refused for good.
            Err(e) if e.offline || e.lasting => Err(e),
            // YouTube sometimes bot-checks a visitor ID; retry with a fresh one.
            Err(e) => {
                log::debug!("retrying with a new visitor ID: {}", e.message);
                let fresh = api.visitor_data(true).await?;
                let result = streams::resolve(video_id, &fresh, max_kbps, itag).await;
                // Only a fresh ID working shows the old one was at fault;
                // both failing points at the song instead.
                if result.is_ok() {
                    api.forget_visitor(visitor);
                }
                result
            }
        };
        log::info!(
            "{video_id}: free stream resolved in {} ms",
            free.elapsed().as_millis()
        );
        match result {
            Ok(stream) => Ok(stream),
            Err(e) if e.offline => Err(e),
            // Signed in, the web client's scrambled URLs are a last resort,
            // read by the Premium solver whether or not the account has Premium.
            Err(e) => match api.cookie().filter(|_| ask_web) {
                Some(cookie) => web_fallback(premium, video_id, &cookie, visitor, max_kbps)
                    .await
                    .map_err(|web| {
                        log::debug!("{video_id}: web client fallback failed: {web}");
                        FetchError {
                            lasting: e.lasting && web.lasting,
                            ..e
                        }
                    }),
                None => Err(e),
            },
        }
    }
}

/// Whether a stream resolved ahead was asked for at `quality`, which a
/// connection gone metered, or back, may have changed since.
fn asked_at(stream: &ResolvedStream, quality: Quality) -> bool {
    stream.asked.is_none_or(|(asked, _)| asked == quality)
}

impl App {
    fn resolver(&self, video_id: String, quality: Quality) -> Resolver {
        let state = self.state.borrow();
        let want_premium = state.signed_in
            && quality == Quality::High
            && state.playback.force_free.as_deref() != Some(video_id.as_str());
        // Known by the queue's track, or the download's.
        let upload = (state.queue.items().chain(&state.download_queue))
            .any(|t| t.upload && t.id == video_id);
        Resolver {
            api: self.api.clone(),
            premium: Arc::clone(&self.premium),
            reopening: state.playback.reopening(&video_id),
            reports_play: state.reports_plays(),
            upload,
            video_id,
            want_premium,
            quality,
            guess: false,
        }
    }

    /// The playing song's stream and when it was resolved, while the player
    /// holds all of it, so a replay plays from memory (its URL may have expired).
    pub(in crate::app) fn held_stream(&self, video_id: &str) -> Option<(ResolvedStream, Instant)> {
        let state = self.state.borrow();
        let (id, stream, at) = state.playback.playing.as_ref()?;
        (id == video_id && self.player.holds(&stream.url)).then(|| (stream.clone(), *at))
    }

    /// The user's own FLAC of the song, a download or local file first, then
    /// a stream held whole or kept, as any other prefetched (for Previous,
    /// say) would download again. A `guess` is a song the pointer rests on
    /// (`Resolver::guess`).
    pub(in crate::app) fn resolve_future(
        self: &Rc<Self>,
        video_id: String,
        prefetched: Option<ResolvedStream>,
        guess: bool,
    ) -> impl Future<Output = Result<ResolvedStream, String>> + Send + 'static {
        let own = self.own_flac(&video_id);
        // Only `own_flac`, `offline_stream` and `find` vouch for a file, which
        // may since have gone.
        let offline = self.offline_stream(&video_id);
        let prefetched = prefetched.filter(|s| s.file.is_none());
        let held = prefetched
            .as_ref()
            .is_some_and(|s| self.player.holds(&s.url));
        let quality = self.state.borrow().settings.quality_now(network::metered);
        let resolver = Resolver {
            guess,
            ..self.resolver(video_id, quality)
        };
        let want_premium = resolver.want_premium;
        // An account taken as without Premium plays any copy kept, but one
        // found to have it after all asks again for those kept meanwhile.
        let premium_copy = want_premium && self.premium.status() != PREMIUM_NO;
        async move {
            if let Some(own) = own
                && let Some(stream) = own.await
            {
                return Ok(stream);
            }
            if let Some(stream) = offline {
                return Ok(stream);
            }
            let prefetched = match prefetched {
                Some(stream) if held => return Ok(stream),
                prefetched => prefetched.filter(|s| asked_at(s, quality)),
            };
            let id = resolver.video_id.clone();
            // Off Tokio's workers, as a sleeping disk can take a while.
            let kept = tokio::task::spawn_blocking(move || {
                AudioCache::default().find(&id, quality, premium_copy)
            });
            if let Ok(Some(stream)) = kept.await {
                return Ok(stream);
            }
            match prefetched {
                Some(stream) => Ok(stream),
                None => match resolver.resolve().await {
                    Ok((stream, settled)) => Ok(ResolvedStream {
                        asked: Some((quality, want_premium && settled)),
                        ..stream
                    }),
                    // Offline, any whole cached copy plays rather than failing.
                    Err(e) if e.offline => {
                        let id = resolver.video_id;
                        let any = tokio::task::spawn_blocking(move || {
                            AudioCache::default().find_any(&id)
                        });
                        match any.await {
                            Ok(Some(stream)) => Ok(stream),
                            _ => Err(e.message),
                        }
                    }
                    Err(e) => Err(e.message),
                },
            }
        }
    }

    /// `video_id`'s stream to download, from YouTube, at the quality set
    /// whether metered or not, as it is kept for good.
    pub(in crate::app) fn keeping_future(
        &self,
        video_id: String,
    ) -> impl Future<Output = Result<ResolvedStream, String>> + Send + 'static {
        let resolver = self.resolver(video_id, self.state.borrow().settings.quality);
        async move { resolver.for_keeping().await }
    }

    /// The player's spec for `video_id`'s stream.
    pub(in crate::app) fn stream_spec(
        &self,
        video_id: &str,
        mut stream: ResolvedStream,
        start_at: f64,
    ) -> StreamSpec {
        let file = stream.file.take();
        // Before the opening takes the mime, which the copy kept is filed with.
        let keep = file
            .is_none()
            .then(|| AudioCache::default().keep(video_id, &stream))
            .flatten();
        let opening = Opening {
            mime: std::mem::take(&mut stream.mime),
            loudness_db: stream.loudness_db,
            start_at,
        };
        let input = match file {
            Some(path) => Input::File(path),
            None => {
                let (source, refresh) = self.remote_source(video_id, stream);
                Input::Stream(source, refresh, keep)
            }
        };
        StreamSpec { input, opening }
    }

    /// Where `video_id`'s stream downloads from. Should googlevideo refuse its
    /// URL partway, the download's thread waits on a fresh one, and should
    /// that be refused too, on one from another client.
    pub(in crate::app) fn remote_source(
        &self,
        video_id: &str,
        stream: ResolvedStream,
    ) -> (Source, Refresh) {
        // As it was asked for; a download's is the quality set.
        let quality = (stream.asked).map_or(self.state.borrow().settings.quality, |(q, _)| q);
        let resolver = Arc::new(self.resolver(video_id.to_owned(), quality));
        let (rt, was_premium, itag) = (self.rt.clone(), stream.premium, stream.itag);
        let mut client = stream.client;
        let refresh = Box::new(move |again| {
            if again && let Some(name) = client {
                streams::cut_off(name);
            }
            let resolver = Arc::clone(&resolver);
            // Spawned rather than driven here: a runtime shutting down on
            // exit drops the task and the wait errors, where this would panic.
            let task = rt.spawn(async move { resolver.refresh(was_premium, itag).await });
            let stream = rt
                .block_on(task)
                .map_err(|_| "the refresh did not finish".to_owned())??;
            client = stream.client;
            Ok(source(stream))
        });
        (source(stream), refresh)
    }

    /// Prepares the Premium player script in the background, so the first
    /// song does not wait for it. Only runs when Premium audio can apply.
    pub(in crate::app) fn warm_premium(self: &Rc<Self>) {
        let wanted = {
            let state = self.state.borrow();
            state.signed_in
                && state.settings.quality_now(network::metered) == Quality::High
                && self.api.has_cookie()
        };
        if !wanted && !premium_dry_run() {
            return;
        }
        let shared = Arc::clone(&self.premium);
        self.rt.spawn(async move {
            if let Err(e) = premium_player(&shared).await {
                premium::diag(format!("could not prepare the player: {e}"));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stream_resolved_ahead_must_match_the_quality_now() {
        let at = |asked| ResolvedStream {
            asked,
            ..Default::default()
        };
        assert!(asked_at(&at(Some((Quality::Low, false))), Quality::Low));
        assert!(!asked_at(&at(Some((Quality::High, true))), Quality::Low));
        assert!(!asked_at(&at(Some((Quality::Low, false))), Quality::High));
        assert!(asked_at(&at(None), Quality::Low), "not asked for here");
    }
}
