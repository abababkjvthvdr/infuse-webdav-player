import { useState, useEffect, useRef, useCallback } from "react";
import { invoke, isTauri } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getVersion } from "@tauri-apps/api/app";
import { openUrl as openExternal } from "@tauri-apps/plugin-opener";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { getCurrentWindow, LogicalSize } from "@tauri-apps/api/window";

import { applySnapshot, CommandGate, commandError, initialView, parseTrackList, readableFileName, sameMedia, trackFraction, volumeAtClick, sliderValueAtKey } from "./player-state";
import type { StateSnapshot, Track } from "./player-state";
import type { LoopMode } from "./components/PlaylistPanel";
import type { SidebarTab } from "./components/Sidebar";
import type { HistoryEntry, Bookmark } from "./library-state";
import { PlaybackHistoryTracker } from "./library-state";
import { useI18n } from "./i18n";
import PlaylistPanel from "./components/PlaylistPanel";
import ChaptersPanel from "./components/ChaptersPanel";
import HistoryPanel from "./components/HistoryPanel";
import BookmarksPanel from "./components/BookmarksPanel";
import Sidebar from "./components/Sidebar";
import TrackMenu from "./components/TrackMenu";
import VideoSettingsMenu from "./components/VideoSettingsMenu";
import VideoEqMenu from "./components/VideoEqMenu";
import KeyboardHandler from "./components/KeyboardHandler";
import SettingsPanel from "./components/SettingsPanel";
import LibraryScreen, { clearTmdbPosterCache } from "./components/LibraryScreen";

const GITHUB_PROJECT_URL = "https://github.com/BrushLLM/brushllm-player";
const GITHUB_RELEASES_URL = "https://github.com/BrushLLM/brushllm-player/releases";

const SUBTITLE_EXTENSIONS = new Set(["srt", "ass", "ssa", "sub", "idx", "vtt", "sup"]);

function formatTime(seconds: number): string {
  if (!isFinite(seconds) || seconds < 0) return "0:00";
  const total = Math.floor(seconds);
  const hours = Math.floor(total / 3600);
  const minutes = Math.floor((total % 3600) / 60);
  const secs = total % 60;
  if (hours > 0) {
    return `${hours}:${String(minutes).padStart(2, "0")}:${String(secs).padStart(2, "0")}`;
  }
  return `${minutes}:${String(secs).padStart(2, "0")}`;
}

function fileExtension(path: string): string {
  const dot = path.lastIndexOf(".");
  return dot >= 0 ? path.slice(dot + 1).toLowerCase() : "";
}

/**
 * Real-time frame-rate read-out for the top-right corner.
 *
 * The big number is what the video output actually presented in the last
 * second, sampled from mpv's frame counter — it dips when a scene stutters and
 * climbs back when it recovers. It is NOT the file's nominal rate: a 25 fps
 * file that is dropping frames must not display "25".
 *
 * "掉" is the number of frames lost during that same second, so it returns to
 * zero once playback recovers instead of freezing at a lifetime total.
 */
function FpsBadge({
  fps,
  declaredFps,
  dropped,
  decoderDropped,
  sampled,
}: {
  fps: number;
  declaredFps: number;
  dropped: number;
  decoderDropped: number;
  sampled: boolean;
}) {
  const { t } = useI18n();
  if (!sampled && !(declaredFps > 0)) return null;
  const fmt = (value: number) =>
    Math.abs(value - Math.round(value)) < 0.01
      ? value.toFixed(0)
      : value.toFixed(1);
  // Falling short of the declared rate (with a little slack for rounding) or
  // losing frames in the last second means the machine cannot keep up.
  const behind = decoderDropped > 0
    || dropped > 0
    || (sampled && declaredFps > 0 && fps < declaredFps * 0.92);
  const value = sampled ? fps : 0;
  return (
    <div
      className={`player-fps ${behind ? "warn" : ""}`}
      title={t("player.fps.hint")}
      role="status"
      aria-live="off"
    >
      <span className="player-fps-value">{sampled ? fmt(value) : "—"}</span>
      <span className="player-fps-unit">fps</span>
      {declaredFps > 0 && (
        <span className="player-fps-drops">
          / {fmt(declaredFps)}
        </span>
      )}
      {dropped > 0 && (
        <span className="player-fps-drops">
          {t("player.fps.dropped")} {dropped}
        </span>
      )}
      {decoderDropped > 0 && (
        <span className="player-fps-drops">
          {t("player.fps.decoder")} {decoderDropped}
        </span>
      )}
      {behind && <span className="player-fps-flag">{t("player.fps.behind")}</span>}
    </div>
  );
}

export default function App() {
  const { t } = useI18n();
  const [view, setView] = useState(initialView);
  const viewRef = useRef(initialView);
  const [stutterToast, setStutterToast] = useState(false);
  const lastStutterId = useRef(0);
  const stutterToastTimer = useRef<number | null>(null);
  // OpenList kernel update notice: transient, no buttons, auto-dismiss 5s.
  const [updateToast, setUpdateToast] = useState<string | null>(null);
  const updateToastTimer = useRef<number | null>(null);
  const [invokeError, setInvokeError] = useState<{ generation: number; message: string } | null>(null);
  const [scrubbing, setScrubbing] = useState(false);
  const [scrubPosition, setScrubPosition] = useState(0);
  const [aboutOpen, setAboutOpen] = useState(false);
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [appVersion, setAppVersion] = useState<string | null>(null);
  const [versionLoading, setVersionLoading] = useState(true);
  const trackRef = useRef<HTMLDivElement>(null);
  const videoAreaRef = useRef<HTMLDivElement>(null);
  const aboutDialogRef = useRef<HTMLElement>(null);
  const aboutCloseRef = useRef<HTMLButtonElement>(null);
  const dragCleanup = useRef<(() => void) | null>(null);
  const mounted = useRef(false);
  const commandGate = useRef(new CommandGate());
  const [libraryError, setLibraryError] = useState<string | null>(null);
  const historyTracker = useRef(new PlaybackHistoryTracker());
  const historyWrites = useRef<Promise<unknown>>(Promise.resolve());
  // The mpv window is a separate native window. These refs drive the
  // "return to the library when mpv closes or the queue ends" behavior.
  const playbackStarted = useRef(false);
  const queueOpened = useRef(false);
  const returnTimer = useRef<number | null>(null);
  // Replacing the current file (clicking another episode, switching server)
  // makes mpv emit an end-file "stop" for the old file. Until the new file
  // is loaded that event must not be mistaken for "playback finished".
  const reloadGuard = useRef(0);
  const reportLibraryError = useCallback((error: unknown) => {
    if (mounted.current) setLibraryError(commandError(error).message);
  }, []);
  const state = view.player;

  // New surfaces: sidebar (playlist/chapters/history/bookmarks), popups, URL dialog.
  const [sidebarOpen, setSidebarOpen] = useState(false);
  const [sidebarTab, setSidebarTab] = useState<SidebarTab>("playlist");
  // PotPlayer-style right-edge playlist: the panel slides in when the pointer
  // reaches the window's right edge in fullscreen, and leaves again once the
  // pointer moves off it. Only a panel this code opened is closed automatically;
  // one the user opened from the toolbar stays.
  const sidebarAutoOpened = useRef(false);
  const [trackMenu, setTrackMenu] = useState<"audio" | "sub" | null>(null);
  // Menu rows come from mpv's live track list so the row you tap is the track
  // that exists right now.
  const [menuTracks, setMenuTracks] = useState<Track[] | null>(null);
  // A manual choice that mpv has not applied yet: retried on every snapshot
  // and by a timer until it sticks.
  const pendingTrack = useRef<{
    kind: "audio" | "sub";
    id: number;
    title: string | null;
    index: number;
  } | null>(null);
  const [videoMenuOpen, setVideoMenuOpen] = useState(false);
  // Online danmaku: on/off + a short toast (loaded count / error).
  const [danmakuOn, setDanmakuOn] = useState(false);
  const [danmakuBusy, setDanmakuBusy] = useState(false);
  const [danmakuToast, setDanmakuToast] = useState("");
  const danmakuToastTimer = useRef<number | null>(null);
  const [eqMenuOpen, setEqMenuOpen] = useState(false);
  const [urlOpen, setUrlOpen] = useState(false);
  const [urlInput, setUrlInput] = useState("");
  const [libraryOpen, setLibraryOpen] = useState(true);
  // Bumped whenever the library comes back so it re-reads playback history.
  const [libraryEpoch, setLibraryEpoch] = useState(0);
  // Bumped when the TMDB key changes so the library remounts and re-fetches
  // every poster (the poster lookups are memoized per session).
  const [posterEpoch, setPosterEpoch] = useState(0);
  // The video lives in a native child window, so mpv cannot go fullscreen
  // itself ("--wid"). Fullscreen therefore resizes the app window and lets
  // the picture fill it.
  const fullscreenRef = useRef(false);
  const fullscreenTransition = useRef(false);
  const [fullscreen, setFullscreen] = useState(false);
  // Picture-in-picture: the whole player window shrinks into an always-on-top,
  // freely resizable mini player. The mode we came from (fullscreen or normal)
  // is remembered so the ◀ button restores it exactly.
  const [pip, setPip] = useState(false);
  const pipRef = useRef(false);
  const pipWasFullscreen = useRef(false);
  // Crop the picture to fill the window (no letterbox bars), like Infuse's
  // "fill" mode. Persisted per user.
  // Start playback in fullscreen so a movie fills the screen instead of
  // sitting in a small window with a big black border.
  // The picture window always covers the whole player area. It used to be
  // reshaped into an exact 16:9 box ("force 16:9"), which on a 16:9 screen put
  // black bars on the left and right *in addition* to the film's own letterbox
  // bars — the single biggest complaint. Bars are now only ever the film's own
  // (or removed entirely by "fill", which crops to the window).
  const [autoFullscreen, setAutoFullscreen] = useState<boolean>(() => {
    if (typeof window === "undefined") return true;
    return window.localStorage.getItem("brushplayer.autoFullscreen") !== "0";
  });
  const [fillScreen, setFillScreen] = useState<boolean>(() => {
    if (typeof window === "undefined") return false;
    return window.localStorage.getItem("brushplayer.fill") === "1";
  });
  // mpv `sub-pos`: 100 = the picture's bottom edge, smaller = higher up. The
  // default sits just above the bottom of the picture, tight against the black
  // bar, so subtitles never land on the black bar and never need adjusting;
  // "fill" crops a few percent off the bottom, so that mode lifts them a little
  // further. The storage key is versioned so an old hand-tuned value (the old
  // key was saved while the user was fighting the position) does not stick.
  const [subPos, setSubPos] = useState<number>(() => {
    if (typeof window === "undefined") return 97;
    const saved = Number(window.localStorage.getItem("brushplayer.subPos.v2"));
    return Number.isFinite(saved) && saved >= 30 && saved <= 100 ? saved : 97;
  });
  // The CC button is only about "can mpv's track list be read". Sidecar
  // subtitles keep arriving in the background after it is already usable, and
  // every menu open re-reads the live list, so late tracks are never lost.
  const [subsReady, setSubsReady] = useState(true);
  // True once the user picked a subtitle for the current episode; automatic
  // selection must not override that.
  const userPickedSubs = useRef(false);
  const lastSubPath = useRef<string>("");
  const sidebarBeforeFullscreen = useRef(false);
  // Fullscreen chrome auto-hides: mouse movement brings the exit icon and the
  // control bar back, five idle seconds send them away again.
  const [controlsIdle, setControlsIdle] = useState(false);
  // Lets early callbacks (playServer / playHistory) hide the UI before the
  // callback itself is declared.
  const sleepControlsRef = useRef<(() => void) | null>(null);
  // Timestamp until which pointer activity is ignored (see wakeControls).
  const activityMuteUntil = useRef(0);
  // Mirrors controlsIdle for the throttled wake path (avoids stale closure).
  const controlsIdleRef = useRef(false);
  const lastWake = useRef(0);
  // Seek-bar hover: the time under the pointer and a cached preview frame.
  const [hoverSeek, setHoverSeek] = useState<{ fraction: number; seconds: number } | null>(null);
  const idleTimer = useRef<number | null>(null);
  // Frame-rate read-out in the top-right corner. Persisted, because once a user
  // cares about dropped frames they want it on every file.
  const [showFps, setShowFps] = useState<boolean>(
    () => (typeof window !== "undefined" ? window.localStorage.getItem("brushplayer.showFps") === "1" : false),
  );
  // Sampled once a second from mpv's frame counter: the *current* rate, not the
  // file's nominal rate and not a lifetime drop total.
  const [frameStats, setFrameStats] = useState<{
    fps: number;
    dropped: number;
    decoderDropped: number;
    sampled: boolean;
  }>({ fps: 0, dropped: 0, decoderDropped: 0, sampled: false });
  // Seek step for the ⏪ / ⏩ buttons and arrow keys (Settings → 快进秒数).
  const [seekStep, setSeekStep] = useState<number>(() => {
    const stored = typeof window !== "undefined" ? Number(window.localStorage.getItem("brushplayer.seekStep")) : NaN;
    return [5, 10, 15, 30].includes(stored) ? stored : 5;
  });
  // Coalesce rapid arrow/button taps into one keyframe seek. Repeated exact
  // seeks over WebDAV serialize behind network reads and feel unresponsive.
  const pendingRelativeSeek = useRef(0);
  const relativeSeekTimer = useRef<number | null>(null);
  const relativeSeekInFlight = useRef(false);

  useEffect(() => {
    const apply = () => {
      const stored = Number(window.localStorage.getItem("brushplayer.seekStep"));
      setSeekStep([5, 10, 15, 30].includes(stored) ? stored : 5);
    };
    window.addEventListener("brushplayer:seek", apply);
    return () => window.removeEventListener("brushplayer:seek", apply);
  }, []);
  // Library data (history is global; bookmarks are per-file).
  const [history, setHistory] = useState<HistoryEntry[]>([]);
  const [bookmarks, setBookmarks] = useState<Bookmark[]>([]);

  const closeAbout = useCallback(() => setAboutOpen(false), []);
  // Stable identity: the settings dialog's focus trap must not re-run on every
  // playback snapshot (that stole focus and cancelled clicks on its buttons).
  const closeSettings = useCallback(() => setSettingsOpen(false), []);

  useEffect(() => {
    if (!aboutOpen || appVersion !== null) return;
    let cancelled = false;
    setVersionLoading(true);
    void getVersion()
      .then((version) => {
        if (!cancelled) setAppVersion(version || "Unavailable");
      })
      .catch(() => {
        if (!cancelled) setAppVersion("Unavailable");
      })
      .finally(() => {
        if (!cancelled) setVersionLoading(false);
      });
    return () => { cancelled = true; };
  }, [aboutOpen, appVersion]);

  useEffect(() => {
    if (!aboutOpen) return;
    const previouslyFocused = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        closeAbout();
        return;
      }
      if (event.key === "Tab") {
        const focusable = aboutDialogRef.current?.querySelectorAll<HTMLElement>(
          "button:not([disabled]), [href], input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex='-1'])",
        );
        if (!focusable?.length) return;
        const items = Array.from(focusable);
        const current = document.activeElement as HTMLElement | null;
        const index = current ? items.indexOf(current) : -1;
        const next = event.shiftKey
          ? (index <= 0 ? items.length - 1 : index - 1)
          : (index === -1 || index === items.length - 1 ? 0 : index + 1);
        event.preventDefault();
        items[next].focus();
      }
    };
    document.addEventListener("keydown", handleKeyDown);
    aboutCloseRef.current?.focus();
    return () => {
      document.removeEventListener("keydown", handleKeyDown);
      if (previouslyFocused?.isConnected) previouslyFocused.focus();
    };
  }, [aboutOpen, closeAbout]);

  const returnToLibrary = useCallback((delay = 0) => {
    if (returnTimer.current !== null) window.clearTimeout(returnTimer.current);
    const fire = () => {
      returnTimer.current = null;
      playbackStarted.current = false;
      // A movie that ends while fullscreen must give the window its title bar
      // (minimise / maximise / close) back.
      void invoke("set_window_fullscreen", { on: false }).catch(() => {});
      setFullscreen(false);
      setControlsIdle(false);
      void invoke("set_video_cursor_hidden", { hidden: false }).catch(() => {});
      setLibraryOpen(true);
    };
    if (delay > 0) returnTimer.current = window.setTimeout(fire, delay);
    else fire();
  }, []);

  // Advance-warming: once the current episode reaches 75%, warm the NEXT queue
  // entry in the background so switching episodes is effectively instant. 75%
  // leaves room for long end-credits. Two guards keep this off the playback
  // path: (1) it only fires at/after 75% of this file, and (2) it fires at most
  // once per media epoch, so the several-per-second snapshots after 75% never
  // re-trigger. The backend read runs on its own thread and never touches mpv,
  // so hitting 75% cannot stall the picture. Fires in every window mode
  // (normal/fullscreen/PiP) because it is driven purely by mpv state events.
  const autoNextPreloadRef = useRef<{ epoch: number; path: string } | null>(null);

  const acceptSnapshot = useCallback((snapshot: StateSnapshot) => {
    const previous = viewRef.current;
    const next = applySnapshot(previous, snapshot);
    const stallId = snapshot.stutterId ?? 0;
    if (stallId > 0 && stallId !== lastStutterId.current) {
      lastStutterId.current = stallId;
      setStutterToast(true);
      if (stutterToastTimer.current !== null) window.clearTimeout(stutterToastTimer.current);
      stutterToastTimer.current = window.setTimeout(() => {
        stutterToastTimer.current = null;
        setStutterToast(false);
      }, 6000);
    }
    if (next.mediaEpoch !== previous.mediaEpoch) {
      lastStutterId.current = 0;
      setStutterToast(false);
    }
    if (next === previous) return;

    // A separate mpv window is the actual video surface. When it is closed
    // or the last queued file ends, bring the library back instead of
    // leaving a dead control-only window behind.
    if (!next.connected) {
      if (playbackStarted.current) returnToLibrary(0);
    } else {
      if (!next.player.idle) playbackStarted.current = true;
      // The queue is prepared silently. Opening the playlist panel here made it
      // appear behind the picture at every playback entry point; it now opens
      // only when the user asks for it.
      if (!queueOpened.current && next.player.playlistCount > 1) {
        queueOpened.current = true;
      }
      if (snapshot.endFile && playbackStarted.current) {
        const moreQueued = next.player.playlistCount > 1
          && next.player.playlistPos >= 0
          && next.player.playlistPos < next.player.playlistCount - 1;
        const reason = snapshot.endFile.reason;
        const replacing = Date.now() < reloadGuard.current;
        // Switching videos keeps mpv playing, so the player surface must stay
        // put. Leaving the library visible here used to leave audio running
        // behind the file list.
        if (!replacing && (reason === "stop" || reason === "quit") && next.player.idle) {
          returnToLibrary(0);
        } else if (!replacing && reason === "eof" && !moreQueued) {
          returnToLibrary(1200);
        }
      }
    }

    // Serialize record/update so a fast EOF cannot save progress before the row exists.
    for (const write of historyTracker.current.accept(next, {
      ended: snapshot.endFile !== null,
      hasPosition: typeof snapshot.properties["time-pos"] === "number",
    })) {
      historyWrites.current = historyWrites.current
        .then(() => invoke(write.command, write.args))
        .catch(reportLibraryError);
    }

    if (!sameMedia(next, previous) || !next.connected) {
      dragCleanup.current?.();
      setScrubbing(false);
      commandGate.current.invalidate();
      setInvokeError(null);
    }

    // Advance-warming at 75%: only once the current file is well into playback
    // do we warm the following queue entry. 75% leaves room for long credits.
    // mpv's playlist filename is the exact URL/path it will load, so this
    // matches playback byte-for-byte. Guard on mediaEpoch so each file warms
    // its successor once, no matter how many snapshots arrive after 75%. This
    // is state-driven, so it works in normal, fullscreen and PiP alike.
    const warmed = autoNextPreloadRef.current;
    const progress = next.player.duration > 0
      ? next.player.position / next.player.duration : 0;
    if (next.connected && !next.player.idle && progress >= 0.75
        && warmed?.epoch !== next.mediaEpoch
        && next.player.playlistPos >= 0
        && next.player.playlistPos < next.player.playlist.length - 1) {
      const nextEntry = next.player.playlist[next.player.playlistPos + 1];
      const target = nextEntry?.filename || "";
      if (target) {
        autoNextPreloadRef.current = { epoch: next.mediaEpoch, path: target };
        void invoke("preload_path", { path: target }).catch(() => {});
      }
    } else if (next.player.idle || !next.connected) {
      autoNextPreloadRef.current = null;
    }

    viewRef.current = next;
    setView(next);
  }, [reportLibraryError, returnToLibrary]);
  const showError = useCallback((error: unknown, fallback: number, sequence: number) => {
    const parsed = commandError(error);
    const generation = parsed.generation ?? fallback;
    // An old request failing after a reconnect cannot poison the new session.
    if (mounted.current && commandGate.current.accepts(sequence) && generation >= viewRef.current.generation) {
      setInvokeError({ generation, message: parsed.message });
    }
  }, []);
  const runCommand = useCallback(async (command: string, args?: Record<string, unknown>) => {
    const generation = viewRef.current.generation;
    const sequence = commandGate.current.begin();
    setInvokeError(null);
    try {
      await invoke(command, args);
      if (mounted.current && commandGate.current.accepts(sequence)) setInvokeError(null);
    }
    catch (error) { showError(error, generation, sequence); }
  }, [showError]);

  const flushRelativeSeek = useCallback((): void => {
    relativeSeekTimer.current = null;
    if (relativeSeekInFlight.current) return;
    const total = pendingRelativeSeek.current;
    pendingRelativeSeek.current = 0;
    if (!total) return;
    relativeSeekInFlight.current = true;
    void runCommand("seek_relative", { seconds: total }).finally(() => {
      relativeSeekInFlight.current = false;
      if (pendingRelativeSeek.current !== 0 && relativeSeekTimer.current === null) {
        relativeSeekTimer.current = window.setTimeout(() => flushRelativeSeek(), 0);
      }
    });
  }, [runCommand]);

  const queueRelativeSeek = useCallback((seconds: number) => {
    if (!Number.isFinite(seconds) || seconds === 0) return;
    pendingRelativeSeek.current += seconds;
    if (relativeSeekTimer.current !== null) window.clearTimeout(relativeSeekTimer.current);
    // Coalesce a quick burst into one keyframe seek instead of queueing many
    // exact seeks that force repeated remote-range reads.
    relativeSeekTimer.current = window.setTimeout(() => flushRelativeSeek(), 300);
  }, [flushRelativeSeek]);

  useEffect(() => () => {
    if (relativeSeekTimer.current !== null) window.clearTimeout(relativeSeekTimer.current);
  }, []);

  // Spawn mpv while the user is still browsing, so pressing play only has to
  // hand over a file. mpv lives as an --idle process for the whole session, so
  // one successful warm is enough; the guard keeps a mouse sweep across the
  // poster grid from firing repeated IPC round-trips. Real playback always
  // calls player_ready itself, so a failed warm is harmless.
  const warmKickedRef = useRef(false);
  const warmPlayer = useCallback(() => {
    if (!isTauri() || warmKickedRef.current || viewRef.current.connected) return;
    warmKickedRef.current = true;
    void invoke<boolean>("player_embedded")
      .then((embedded) => {
        if (!embedded || viewRef.current.connected) return;
        void invoke<StateSnapshot>("player_ready").then(acceptSnapshot).catch(() => {});
      })
      .catch(() => {});
  }, [acceptSnapshot]);

  const ensurePlayerReady = useCallback(async () => {
    const snapshot = await invoke<StateSnapshot>("player_ready");
    acceptSnapshot(snapshot);
  }, [acceptSnapshot]);

  const [returnTarget, setReturnTarget] = useState<{ serverId: string; path: string } | null>(null);

  const playServer = useCallback(async (
    server: { id: string },
    item: { id: string },
    folderPath: string,
    queue: string[],
    deriveQueue: boolean,
    startIndex: number | null = null,
    startAt: number | null = null,
    returnTo: { serverId: string; path: string } | null = null,
    fallbackBaseUrl: string | null = null,
  ) => {
    playbackStarted.current = false;
    queueOpened.current = false;
    reloadGuard.current = Date.now() + 8000;
    setReturnTarget(returnTo);
    // Switch to the player immediately: mpv needs a moment to spawn and
    // buffer, and the file list must not look frozen meanwhile.
    setLibraryOpen(false);
    // Every playback entry point (home posters, media server, history, keyboard
    // switch) lands here, so this is where the pointer has to go away: the very
    // first frame must be a clean picture, with the cursor reappearing only when
    // the user actually moves the mouse.
    sleepControlsRef.current?.();
    void invoke("ui_log", {
      message: `play request: item=${item.id} folder=${folderPath} server=${server.id} queue=${queue.length} start=${startIndex}`,
    }).catch(() => {});
    try {
      await invoke("servers_play_queue", {
        serverId: server.id,
        itemId: item.id,
        folderPath,
        queue,
        deriveQueue,
        startIndex,
        startPosition: startAt,
        fallbackBaseUrl,
      });
      await ensurePlayerReady();
    } catch (error) {
      setLibraryOpen(true);
      throw error;
    }
  }, [ensurePlayerReady]);

  const playHistory = useCallback(async (path: string) => {
    playbackStarted.current = false;
    queueOpened.current = false;
    reloadGuard.current = Date.now() + 8000;
    setLibraryOpen(false);
    sleepControlsRef.current?.();
    try {
      await invoke("history_play", { path });
      playbackStarted.current = true;
      await ensurePlayerReady();
    } catch (error) {
      setLibraryOpen(true);
      throw error;
    }
  }, [ensurePlayerReady]);

  useEffect(() => {
    mounted.current = true;
    let cancelled = false;
    let unlisten: (() => void) | undefined;
    if (!isTauri()) return () => { mounted.current = false; };
    void (async () => {
      try {
        // Register the event listener first; mpv is started lazily by the
        // first playback, so launching the app into the library does not
        // leave an empty native video window on screen.
        const stop = await listen<StateSnapshot>("mpv-state", (event) => {
          if (!cancelled) acceptSnapshot(event.payload);
        });
        if (cancelled) { stop(); return; }
        unlisten = stop;
      } catch (error) {
        if (!cancelled) showError(error, viewRef.current.generation, commandGate.current.begin());
      }
    })();
    return () => {
      cancelled = true;
      mounted.current = false;
      commandGate.current.invalidate();
      if (returnTimer.current !== null) window.clearTimeout(returnTimer.current);
      unlisten?.();
      dragCleanup.current?.();
    };
  }, [acceptSnapshot, showError]);

  // "Open with" / double-click a video: the path arrives as an argument and
  // must start playing in this window.
  useEffect(() => {
    if (!isTauri()) return;
    let stop: (() => void) | undefined;
    const openPath = (value: unknown) => {
      if (typeof value !== "string" || !value) return;
      playbackStarted.current = true;
      queueOpened.current = false;
      setLibraryOpen(false);
      void invoke("load_file", { path: value }).catch((error) => {
        showError(error, viewRef.current.generation, commandGate.current.begin());
      });
    };
    void invoke<string | null>("take_pending_open")
      .then((path) => { if (path) openPath(path); })
      .catch(() => {});
    void listen<string>("open-file", (event) => openPath(event.payload))
      .then((unlisten) => { stop = unlisten; })
      .catch(() => {});
    return () => stop?.();
  }, [showError]);

  // Parked in the tray: playback was stopped by the backend, so restore the
  // library instead of an empty player screen when the window comes back.
  useEffect(() => {
    if (!isTauri()) return;
    let stop: (() => void) | undefined;
    void listen("player-parked", () => {
      playbackStarted.current = false;
      queueOpened.current = false;
      setLibraryOpen(true);
    })
      .then((unlisten) => { stop = unlisten; })
      .catch(() => {});
    return () => stop?.();
  }, []);

  // Volume / mute and PiP sizing keys are owned exclusively by the native
  // low-level keyboard hooks (install_volume_hotkeys + install_pip_size_hotkeys
  // in video_host.rs). Those hooks are global, so they fire whether focus is on
  // the webview or the native video window. There used to be a DOM keydown here
  // that treated the MAIN-ROW +/- (=/-, left of Backspace) as volume; that made
  // those keys change volume even in PiP, fighting the PiP-size hook. Referring
  // to the native hooks only: numpad +/- = volume, main-row +/- = PiP size.

  // Ctrl +/- and Ctrl+0 from the native keyboard hook (the video window owns
  // the keyboard while it plays).
  useEffect(() => {
    if (!isTauri()) return;
    const stops: (() => void)[] = [];
    void listen("volume-mute", () => {
      const muted = viewRef.current.player.muted;
      void invoke("set_property", { name: "mute", value: muted ? "no" : "yes" }).catch(() => {});
    })
      .then((unlisten) => stops.push(unlisten))
      .catch(() => {});
    void listen<number>("volume-step", (event) => {
      const delta = Number(event.payload) || 0;
      const next = Math.min(130, Math.max(0, Math.round(viewRef.current.player.volume + delta)));
      void invoke("set_property", { name: "volume", value: String(next) }).catch(() => {});
    })
      .then((unlisten) => stops.push(unlisten))
      .catch(() => {});
    return () => {
      for (const stop of stops) stop();
    };
  }, []);

  // Mouse defaults (single click = pause/play) can be turned off in Settings.
  useEffect(() => {
    if (!isTauri()) return;
    const apply = () => {
      if (!viewRef.current.connected) return;
      const enabled = window.localStorage.getItem("brushplayer.mouseClickPause") !== "off";
      // The native global hook owns the video's click gesture. Ensure mpv never
      // also pauses on release; otherwise the same physical click toggles pause
      // twice and leaves controls/space/play buttons appearing unresponsive.
      void invoke("send_command", { args: ["keybind", "MBTN_LEFT", "ignore"] }).catch(() => {});
      void invoke("send_command", { args: ["keybind", "MBTN_LEFT_DBL", "ignore"] }).catch(() => {});
    };
    apply();
    window.addEventListener("brushplayer:mouse", apply);
    return () => window.removeEventListener("brushplayer:mouse", apply);
  }, [view.connected]);

  // Apply picture settings once per file (and when the user changes them).
  // Re-applying on every state tick made mpv reconfigure the video output all
  // the time, which looked like stutter and undid the manual aspect choice.
  // `panscan` is driven by the layout effect below, which knows both the
  // picture and the frame it has to fit into.
  const appliedPicture = useRef<string>("");
  useEffect(() => {
    if (!isTauri() || view.player.idle || !view.connected) return;
    const key = `${view.mediaEpoch}|${fillScreen}`;
    if (appliedPicture.current === key) return;
    appliedPicture.current = key;
    // Writing `video-aspect-override` makes mpv rebuild its video output, which
    // costs a visible hitch. The value is already the default (-1) for a fresh
    // file, so only write it when something actually changed it.
    // "-1" already means "use the file's own aspect" — nothing to restore.
    if (!view.player.aspectMode || view.player.aspectMode === "-1") return;
    void invoke("set_property", {
      name: "video-aspect-override",
      value: "-1",
    }).catch(() => {});
  }, [view.mediaEpoch, fillScreen, view.connected, view.player.idle, view.player.aspectMode]);

  // Every media change re-attaches that episode's sidecars: auto-advancing to
  // episode 2 must not depend on the background queue watcher.
  useEffect(() => {
    if (!isTauri() || view.player.idle || !view.connected) return;
    const currentPath = view.player.fileName ?? "";
    if (lastSubPath.current !== currentPath) {
      lastSubPath.current = currentPath;
      userPickedSubs.current = false;
    }
    pendingTrack.current = null;
    // Do not grey out CC while sidecars download: mpv's own tracks (embedded
    // ones, the common case) are readable immediately, and the menu re-reads
    // the live list on every open, so a sidecar that arrives later still shows.
    setSubsReady(true);
    let autoTimer = 0;
    // mpv may not publish `path` yet 600ms after the media change; retry a few
    // times so a slow episode still gets its sidecars.
    let timer = 0;
    const refresh = (attempt: number) => {
      void invoke<{ ready: boolean; attached: number }>("subtitles_refresh")
        .catch(() => ({ ready: true, attached: 0 }))
        .then((result) => {
          // Retry only while mpv has no file yet; "no sidecars" is final.
          if (!result.ready && attempt < 5) {
            timer = window.setTimeout(() => refresh(attempt + 1), 400);
            return;
          }
          setSubsReady(true);
          if (!userPickedSubs.current && viewRef.current.player.subtitleTrackId === null) {
            // Keep trying until mpv lists subtitles: the track list can appear
            // a few seconds after the file starts on a slow stream.
            const auto = (attempt: number) => {
              if (userPickedSubs.current || viewRef.current.player.subtitleTrackId !== null) return;
              void invoke<number | null>("auto_select_subtitle")
                .then((picked) => {
                  if (picked !== null || attempt >= 10) return;
                  autoTimer = window.setTimeout(() => auto(attempt + 1), 600);
                })
                .catch(() => {
                  if (attempt < 10) autoTimer = window.setTimeout(() => auto(attempt + 1), 600);
                });
            };
            auto(0);
          }
        });
    };
    timer = window.setTimeout(() => refresh(0), 200);
    return () => {
      window.clearTimeout(timer);
      window.clearTimeout(autoTimer);
    };
  }, [view.mediaEpoch, view.connected, view.player.idle]);

  // Drag & drop: subtitle files go to sub-add, media files to the playlist
  // (IINA VideoView drag behavior: classify by extension, batch-load media).
  useEffect(() => {
    let unlisten: (() => void) | undefined;
    let cancelled = false;
    if (!isTauri()) return;
    void getCurrentWebview().onDragDropEvent((event) => {
      if (event.payload.type !== "drop") return;
      const paths = event.payload.paths;
      const subtitles = paths.filter((path) => SUBTITLE_EXTENSIONS.has(fileExtension(path)));
      const media = paths.filter((path) => !SUBTITLE_EXTENSIONS.has(fileExtension(path)));
      if (media.length > 0) void runCommand("load_files", { paths: media });
      for (const path of subtitles) void runCommand("add_subtitle", { path });
    }).then((stop) => {
      if (cancelled) stop();
      else unlisten = stop;
    }).catch((error) => { if (!cancelled) showError(error, viewRef.current.generation, commandGate.current.begin()); });
    return () => { cancelled = true; unlisten?.(); };
  }, [runCommand, showError]);

  // History list: refresh when the history tab becomes visible and after
  // every media change (a play was recorded).
  useEffect(() => {
    if (!sidebarOpen || sidebarTab !== "history") return;
    let cancelled = false;
    void historyWrites.current.then(() => invoke<HistoryEntry[]>("history_list"))
      .then((entries) => { if (!cancelled) setHistory(entries); })
      .catch((error) => { if (!cancelled) reportLibraryError(error); });
    return () => { cancelled = true; };
  }, [sidebarOpen, sidebarTab, state.mediaPath, state.idle, view.generation, view.mediaEpoch]);

  // Bookmarks are per-file: refresh on tab open and on media change.
  useEffect(() => {
    setBookmarks([]);
    if (!sidebarOpen || sidebarTab !== "bookmarks" || !state.mediaPath) return;
    let cancelled = false;
    void invoke<Bookmark[]>("bookmark_list", { path: state.mediaPath })
      .then((list) => { if (!cancelled) setBookmarks(list); })
      .catch((error) => { if (!cancelled) reportLibraryError(error); });
    return () => { cancelled = true; };
  }, [sidebarOpen, sidebarTab, state.mediaPath, view.generation, view.mediaEpoch]);

  // Dismissable error: the invoke-side error clears on dismiss or as soon
  // as a fresh snapshot reports a healthy connection; snapshot-side errors
  // (view.error) already clear on the next clean snapshot.
  useEffect(() => {
    if (view.connected) setInvokeError(null);
  }, [view.connected]);

  useEffect(() => {
    if (libraryOpen) setLibraryEpoch((value) => value + 1);
  }, [libraryOpen]);

  // TMDB key saved in Settings: drop the session poster cache and remount the
  // library so every poster is looked up again with the new key.
  useEffect(() => {
    const reload = () => {
      clearTmdbPosterCache();
      setPosterEpoch((value) => value + 1);
    };
    window.addEventListener("brushplayer:tmdb-key-changed", reload);
    return () => window.removeEventListener("brushplayer:tmdb-key-changed", reload);
  }, []);

  const rawError = invokeError && invokeError.generation >= view.generation ? invokeError.message : view.error;
  // Localize the mpv end-file error (technical English like "no audio or
  // video data played"); the raw string stays as the tooltip detail.
  const isMpvLoadError = !libraryError && !invokeError && view.error !== null && view.error !== undefined;
  // While mpv is actually playing, a stale load error from the previous file
  // must never cover the external-player card. Real load failures leave the
  // player idle, where the banner is still shown.
  const error = libraryError || (!state.idle ? null : (isMpvLoadError ? t("player.load-failed") : rawError));
  const errorDetail = isMpvLoadError ? rawError : null;
  const dismissError = () => { setLibraryError(null); setInvokeError(null); };

  const effectivePosition = scrubbing ? scrubPosition : state.position;
  const progress = state.duration > 0 ? Math.min(effectivePosition / state.duration, 1) : 0;

  // Progress scrubbing sends one acknowledged seek at mouse-up. Geometry is
  // bounded and a reconnect/unmount cancels the old gesture.
  const handleTrackMouseDown = useCallback((e: React.MouseEvent) => {
    if (!trackRef.current || state.duration <= 0 || !view.ready || state.idle) return;
    const rect = trackRef.current.getBoundingClientRect();
    const fraction = trackFraction(e.clientX, rect.left, rect.width);
    if (fraction === null) return;
    dragCleanup.current?.();
    setScrubbing(true);
    setScrubPosition(fraction * state.duration);
    const media = { generation: view.generation, mediaEpoch: view.mediaEpoch };
    const onMouseMove = (e: MouseEvent) => {
      const fraction = trackFraction(e.clientX, rect.left, rect.width);
      if (fraction !== null) setScrubPosition(fraction * state.duration);
    };
    const cleanup = () => {
      window.removeEventListener("mousemove", onMouseMove);
      window.removeEventListener("mouseup", onMouseUp);
      dragCleanup.current = null;
    };
    const onMouseUp = (e: MouseEvent) => {
      const fraction = trackFraction(e.clientX, rect.left, rect.width);
      setScrubbing(false);
      cleanup();
      if (fraction !== null && sameMedia(media, viewRef.current) && viewRef.current.connected) {
        void runCommand("seek", { position: fraction * state.duration });
      }
    };
    dragCleanup.current = cleanup;
    window.addEventListener("mousemove", onMouseMove);
    window.addEventListener("mouseup", onMouseUp);
  }, [state.duration, state.idle, view.ready, view.generation, view.mediaEpoch, runCommand]);

  const togglePlay = () => runCommand("toggle_pause");
  const seekRelative = (s: number) => queueRelativeSeek(s);
  const setVolume = (v: number) => runCommand("set_property", { name: "volume", value: String(v) });
  const setSpeed = (s: number) => runCommand("set_property", { name: "speed", value: String(s) });
  const toggleMute = () => runCommand("set_property", { name: "mute", value: state.muted ? "no" : "yes" });
  // mpv rebuilds its video output whenever an expensive property is written
  // again with the value it already has (`hwdec` restarts the decoder, the
  // aspect override and panscan re-create the VO). On a WebDAV stream that is
  // a visible stall or a black frame, so identical writes are dropped here:
  // the menus can be clicked as often as the user likes without ever
  // interrupting playback.
  const writtenProperties = useRef<Map<string, string>>(new Map());
  const setProperty = (name: string, value: string) => {
    if (writtenProperties.current.get(name) === value) return;
    writtenProperties.current.set(name, value);
    return runCommand("set_property", { name, value });
  };
  // A new file (or a restarted mpv) resets the per-file properties, so the
  // "already written" cache must not outlive it.
  useEffect(() => {
    writtenProperties.current.clear();
  }, [view.generation, view.mediaEpoch, view.connected]);

  // Where the subtitle band sits (mpv `sub-pos`, percentage of the picture
  // height, 100 = bottom).
  //
  // Only written when the value actually changes. Writing it on every media
  // change forced mpv to re-lay out the subtitle layer a few seconds into each
  // new file — exactly when the buffer is thinnest — which was the hitch at
  // ~3 s into every episode.
  const appliedSubPos = useRef<string>("");
  const lastSubPosMedia = useRef<number>(-1);
  useEffect(() => {
    if (!isTauri() || view.player.idle || !view.connected) return;
    const value = String(subPos);
    if (appliedSubPos.current === value) return;
    // Nothing to do on a media change when the position is already the one mpv
    // is using: an identical write still costs a subtitle-layer relayout, and
    // that relayout landing a few seconds into a new file was the visible hitch.
    if (appliedSubPos.current === value && lastSubPosMedia.current === view.mediaEpoch) return;
    lastSubPosMedia.current = view.mediaEpoch;
    appliedSubPos.current = value;
    void invoke("set_property", { name: "sub-pos", value }).catch(() => {});
  }, [subPos, view.mediaEpoch, view.connected, view.player.idle]);

  const applySubPos = (next: number) => {
    const clamped = Math.max(30, Math.min(100, Math.round(next)));
    setSubPos(clamped);
    window.localStorage.setItem("brushplayer.subPos.v2", String(clamped));
    // The effect above pushes the value to mpv; writing it here as well would
    // send every nudge twice.
  };
  const sendMpv = (args: (string | number)[]) => runCommand("send_command", { args });

  // "去黑边" on/off: the single place that owns the fill mode. The menu toggle,
  // the Reset-picture button and the Ctrl+Q shortcut all go through here, so the
  // mpv property, the stored preference and the UI can never disagree.
  const setFillMode = useCallback((next: boolean) => {
    setFillScreen(next);
    window.localStorage.setItem("brushplayer.fill", next ? "1" : "0");
    void invoke("set_property", { name: "panscan", value: next ? "1" : "0" }).catch(() => {});
    // Cropping also crops the bottom of the frame: keep subtitles just inside
    // the visible edge instead of letting them be cut in half.
    if (next) {
      const storedPos = Number(window.localStorage.getItem("brushplayer.subPos.v2"));
      const position = Number.isFinite(storedPos) && storedPos >= 30 && storedPos <= 100 ? storedPos : 97;
      if (position > 92) applySubPos(92);
    }
  }, []);

  // Latest fill mode, so Ctrl+Q can flip it without re-binding the handler on
  // every toggle (a stale closure would keep turning it on).
  const fillScreenRef = useRef(fillScreen);
  fillScreenRef.current = fillScreen;

  // Ctrl+Q: flip the current mode in both directions — on when it was off, off
  // when it was on, repeatable as often as you like.
  const toggleFill = useCallback(() => {
    setFillMode(!fillScreenRef.current);
  }, [setFillMode]);
  // Read by the global-hotkey listener, which is registered once and must not
  // capture a stale callback.
  const toggleFillRef = useRef<(() => void) | null>(null);
  toggleFillRef.current = toggleFill;

  // Hover prewarm for playlist rows: entry.filename is the exact playback URL
  // mpv already holds. The backend reads only a few MiB in the background and
  // never touches the player, so this cannot disturb the playing picture.
  const preloadPlaylistEntry = (entry: { filename: string }) => {
    void invoke("preload_path", { path: entry.filename }).catch(() => {});
  };

  // Playlist actions (IINA SidebarPlaylistPane command surface).
  const playPlaylistIndex = (index: number) => sendMpv(["playlist-play-index", index]);
  const removePlaylistIndex = (index: number) => sendMpv(["playlist-remove", index]);
  const clearPlaylist = () => runCommand("playlist_command", { op: "clear" });
  const shufflePlaylist = () => runCommand("playlist_command", { op: "shuffle" });
  const setLoopMode = (mode: LoopMode) => {
    setProperty("loop-file", mode === "file" ? "inf" : "no");
    setProperty("loop-playlist", mode === "playlist" ? "inf" : "no");
  };
  const selectChapter = (index: number) => {
    const chapter = state.chapters[index];
    if (chapter) void runCommand("seek", { position: chapter.time });
  };
  // Let Rust read mpv's live track list and pick the track: the menu can be one
  // media change behind, and an id from a stale snapshot is silently ignored.
  const selectTrack = (
    kind: "audio" | "sub",
    track: { id: number; title: string | null; index: number } | null,
  ) => {
    if (!track) {
      setProperty(kind === "audio" ? "aid" : "sid", "no");
      return;
    }
    // One click is enough: keep asking until mpv really has this track, then
    // stop immediately (no endless retry).
    pendingTrack.current = { kind, id: track.id, title: track.title, index: track.index };
    void invoke("ui_log", {
      message: `pick ${kind} id=${track.id} title=${track.title} index=${track.index}`,
    }).catch(() => {});
    const apply = (attempt: number) => {
      const pending = pendingTrack.current;
      if (!pending) return;
      void invoke<{ found: boolean; applied: number | null }>("select_track", {
        kind: pending.kind === "audio" ? "audio" : "sub",
        id: pending.id,
        title: pending.title,
        index: pending.index,
      })
        .then(async (result) => {
          const snapshot = await invoke<StateSnapshot>("player_snapshot");
          acceptSnapshot(snapshot);
          // Read the parsed view, not the raw property (it can be a string).
          const live = pending.kind === "audio"
            ? viewRef.current.player.audioTrackId
            : viewRef.current.player.subtitleTrackId;
          // `applied` is what mpv actually holds after the write. A subtitle
          // that mpv accepted but has not decoded yet still counts as done:
          // retrying it four more times reloaded the stream and left the user
          // with nothing on screen.
          if (result.found && result.applied !== null && live === result.applied) {
            pendingTrack.current = null;
            return;
          }
          if (attempt < 2) window.setTimeout(() => apply(attempt + 1), 260);
          else pendingTrack.current = null;
        })
        .catch(() => {
          if (attempt < 2) window.setTimeout(() => apply(attempt + 1), 260);
          else pendingTrack.current = null;
        });
    };
    apply(0);
  };

  // A-B loop: the mpv "ab-loop" command cycles set-A -> set-B -> clear
  // (IINA PlayerCore.abLoop three-state cycle).
  const abLoopActive = state.abLoopA !== null || state.abLoopB !== null;
  const toggleAbLoop = () => sendMpv(["ab-loop"]);

  // Always on top: dual-track like IINA isOntop — the OS window level and
  // the mpv "ontop" property stay in sync.
  const toggleOnTop = () => {
    const next = !state.onTop;
    if (isTauri()) void getCurrentWindow().setAlwaysOnTop(next).catch((error) => showError(error, view.generation, commandGate.current.begin()));
    setProperty("ontop", next ? "yes" : "no");
    // Persist the user's explicit choice. Default is OFF; once toggled it stays
    // until the user toggles again — nothing in the app silently changes it.
    try { window.localStorage.setItem("brushplayer.ontop", next ? "on" : "off"); } catch {}
  };
  // Global Ctrl+A hotkey (from Rust) calls this ref, so it always sees the
  // latest onTop state regardless of which page/view is currently mounted.
  const toggleOnTopRef = useRef(toggleOnTop);
  toggleOnTopRef.current = toggleOnTop;

  // Restore the remembered always-on-top preference on launch. Default OFF.
  // Applied to both the OS window and mpv so the two never disagree.
  useEffect(() => {
    if (!isTauri()) return;
    let on = false;
    try { on = window.localStorage.getItem("brushplayer.ontop") === "on"; } catch {}
    void getCurrentWindow().setAlwaysOnTop(on).catch(() => {});
    void invoke("set_property", { name: "ontop", value: on ? "yes" : "no" }).catch(() => {});
  }, []);

  // Always-on-top stays latched for the whole session. It used to be dropped
  // whenever the window lost focus, which made the setting look intermittent:
  // clicking any other window silently turned "on top" off until focus came
  // back. Now the flag is applied once at startup (see tauri.conf.json and the
  // mpv --ontop launch arg) and only the user's own button can change it — no
  // focus-driven toggling. Note that turn 2's file dialogs are now bound to
  // this window as their parent, so a topmost player can no longer hide them.

  // Visible "back" affordance: mpv is embedded, so leaving playback must be
  // a normal in-app action instead of closing a window.
  const wakeControls = useCallback(() => {
    // Ignore activity for a moment after hiding: entering fullscreen provokes
    // window messages that are not real mouse movement, and they used to bring
    // the cursor back instantly on the first play.
    const now = Date.now();
    if (now < activityMuteUntil.current) return;
    // While already awake, throttle repeated activity to 400ms. A resting
    // high-DPI mouse emits a stream of tiny movements; each one used to restart
    // the 5s timer, so the controls/cursor never had a chance to hide.
    if (!controlsIdleRef.current && now - lastWake.current < 400) return;
    lastWake.current = now;
    controlsIdleRef.current = false;
    setControlsIdle(false);
    void invoke("set_video_cursor_hidden", { hidden: false }).catch(() => {});
    // Restore the OS title bar (min/max/close) on activity.
    void invoke("set_window_decorations", { visible: true }).catch(() => {});
    if (idleTimer.current !== null) window.clearTimeout(idleTimer.current);
    idleTimer.current = window.setTimeout(() => {
      idleTimer.current = null;
      controlsIdleRef.current = true;
      setControlsIdle(true);
      void invoke("set_video_cursor_hidden", { hidden: true }).catch(() => {});
      // Hide the OS title bar too -> truly borderless idle picture.
      void invoke("set_window_decorations", { visible: false }).catch(() => {});
      // Briefly ignore activity right after hiding so residual pointer
      // messages do not wake it instantly.
      activityMuteUntil.current = Date.now() + 350;
    }, 5000);
  }, []);

  // Fullscreen playback starts clean: no control bar and no pointer until the
  // user actually moves the mouse, which then calls wakeControls as usual.
  const sleepControls = useCallback(() => {
    if (idleTimer.current !== null) {
      window.clearTimeout(idleTimer.current);
      idleTimer.current = null;
    }
    activityMuteUntil.current = Date.now() + 900;
    controlsIdleRef.current = true;
    setControlsIdle(true);
    void invoke("set_video_cursor_hidden", { hidden: true }).catch(() => {});
    void invoke("set_window_decorations", { visible: false }).catch(() => {});
  }, []);
  sleepControlsRef.current = sleepControls;

  const enterFullscreenUi = useCallback((on: boolean) => {
    const changed = fullscreenRef.current !== on;
    fullscreenRef.current = on;
    fullscreenTransition.current = false;
    if (!changed) return;
    setFullscreen(on);
    if (on) {
      sidebarBeforeFullscreen.current = sidebarOpen;
      setSidebarOpen(false);
      sleepControls();
    } else {
      // Leaving fullscreen (incl. the auto-fullscreen on open) must restart the
      // idle cycle, otherwise the normal window keeps the cursor/chrome forever.
      // wakeControls restores cursor, OS decorations and re-arms the 5s timer.
      wakeControls();
    }
    if (!on && sidebarBeforeFullscreen.current) {
      setSidebarOpen(true);
      sidebarBeforeFullscreen.current = false;
    }
  }, [sidebarOpen, sleepControls, wakeControls]);

  const toggleFullscreen = useCallback(async (force?: boolean) => {
    if (!isTauri() || fullscreenTransition.current) return;
    const current = fullscreenRef.current;
    const next = typeof force === "boolean" ? force : !current;
    if (next === current) return;
    fullscreenTransition.current = true;
    try {
      // Rust owns this: borderless, monitor-sized, topmost. The fullscreen-
      // changed event updates the ref/state as the single source of truth.
      await invoke("set_window_fullscreen", { on: next });
    } catch {
      fullscreenTransition.current = false;
      // Leave the state untouched when the window manager refuses.
    }
  }, []);

  const enterPip = useCallback(async () => {
    if (!isTauri() || pipRef.current) return;
    pipWasFullscreen.current = fullscreenRef.current;
    try {
      // Backend leaves native fullscreen (silently) and shrinks the window.
      await invoke("pip_enter");
      pipRef.current = true;
      setPip(true);
      // Backend did not emit fullscreen-changed for the silent exit; keep UI
      // in sync so the mini window shows the normal (compact) chrome.
      if (pipWasFullscreen.current) {
        fullscreenRef.current = false;
        setFullscreen(false);
      }
      wakeControls();
    } catch {
      // Window manager refused — stay in the current mode.
    }
  }, [wakeControls]);

  const exitPip = useCallback(async () => {
    if (!isTauri() || !pipRef.current) return;
    try {
      // Backend restores geometry and, if needed, re-enters fullscreen via an
      // emitted fullscreen-changed that the listener below turns into UI state.
      await invoke("pip_exit");
      pipRef.current = false;
      setPip(false);
      wakeControls();
    } catch {
      // Keep PiP if the restore failed; the user can retry with the ◀ button.
    }
  }, [wakeControls]);

  // Opening a video applies the fullscreen preference exactly once per file.
  // Triggering on the play/pause state instead was a trap: resizing the window
  // during a fullscreen transition makes mpv report "idle" for a moment, which
  // looked like a brand new playback, re-applied the preference, resized the
  // window again — an endless flicker that also swallowed every click.
  // `mediaEpoch` only changes when a different file is loaded.
  const autoFullscreenRef = useRef(autoFullscreen);
  autoFullscreenRef.current = autoFullscreen;
  // A new file really starting is the moment the picture must be clean: the
  // click that opened it, the view switch and the fullscreen transition all
  // produce activity that used to leave the pointer on screen.
  const hiddenEpoch = useRef(-1);
  useEffect(() => {
    if (!view.connected || view.player.idle) return;
    if (hiddenEpoch.current === view.mediaEpoch) return;
    hiddenEpoch.current = view.mediaEpoch;
    sleepControlsRef.current?.();
  }, [view.mediaEpoch, view.connected, view.player.idle]);

  const autoFullscreenEpoch = useRef(-1);
  useEffect(() => {
    if (!view.connected || view.player.idle) return;
    if (autoFullscreenEpoch.current === view.mediaEpoch) return;
    autoFullscreenEpoch.current = view.mediaEpoch;
    // In PiP a file change must NOT touch fullscreen: toggling it calls the
    // backend set_fullscreen(), which tears down the little PiP window and
    // drops the user back to normal mode. Consume the epoch and keep PiP.
    if (pipRef.current) return;
    void toggleFullscreen(autoFullscreenRef.current);
  }, [view.mediaEpoch, view.connected, view.player.idle, toggleFullscreen]);

  // Flipping the switch while a video is already playing takes effect at once
  // instead of waiting for the next file.
  const autoFullscreenApplied = useRef(autoFullscreen);
  useEffect(() => {
    if (autoFullscreenApplied.current === autoFullscreen) return;
    autoFullscreenApplied.current = autoFullscreen;
    if (!view.connected || view.player.idle) return;
    // Same guarantee as the per-file effect: flipping the fullscreen setting
    // while in PiP must not silently drop out of PiP.
    if (pipRef.current) return;
    void toggleFullscreen(autoFullscreen);
  }, [autoFullscreen, view.connected, view.player.idle, toggleFullscreen]);

  // Resume playback position for EVERY file from EVERY entry point.
  // Progress is saved to `history` every 5s and on every file switch, but only
  // the "history" panel used to read it back. mpv's own watch-later file is not
  // reliable for stream URLs (its name is derived from the URL, which carries
  // changing auth/tokens), so a file opened from a poster, a folder, or via a
  // playlist step inside PiP always restarted from zero. On each new file we
  // now look up the saved position in our own history and seek there. This is
  // mode-agnostic: normal, fullscreen and PiP all go through the same mpv state.
  const resumeEpoch = useRef(-1);
  useEffect(() => {
    if (!view.connected || view.player.idle) return;
    if (resumeEpoch.current === view.mediaEpoch) return;
    const epoch = view.mediaEpoch;
    resumeEpoch.current = epoch;

    let cancelled = false;
    let timer = 0;
    let tries = 0;
    const attempt = () => {
      if (cancelled) return;
      const cur = viewRef.current;
      if (cur.mediaEpoch !== epoch || !cur.connected || cur.player.idle) return;
      const path = cur.player.mediaPath;
      // Wait for mpv to report both the path and a real duration before we try
      // to resume (both arrive a moment after loadfile on a network stream).
      if ((!path || cur.player.duration <= 0) && tries < 20) {
        tries += 1;
        timer = window.setTimeout(attempt, 150);
        return;
      }
      if (!path && tries >= 20) return;
      const durNow = cur.player.duration;
      const posNow = cur.player.position;
      // Let the freshly loaded file settle for a beat, then read the checkpoint.
      timer = window.setTimeout(() => {
        if (cancelled) return;
        const now = viewRef.current;
        if (now.mediaEpoch !== epoch || !now.connected || now.player.idle) return;
        void historyWrites.current
          .then(() => invoke<HistoryEntry[]>("history_list"))
          .then((entries) => {
            if (cancelled) return;
            const hit = entries.find((entry) => entry.path === path);
            if (!hit) return;
            const pos = hit.position;
            const dur = hit.duration > 0 ? hit.duration : durNow;
            if (!Number.isFinite(pos) || pos < 3) return;          // never really started
            if (dur > 0 && pos >= dur - 5) return;                 // already finished
            if (posNow > pos + 3) return;                          // user already seeked past it
            void invoke("ui_log", { message: `resume: ${path} -> ${pos.toFixed(1)}s` }).catch(() => {});
            void invoke("seek", { position: pos }).catch(() => {});
          })
          .catch(() => {});
      }, 150);
    };
    // Start quickly; attempt() already polls until path/duration are ready, so
    // a long fixed delay here only made every resume slower for no benefit.
    timer = window.setTimeout(attempt, 80);
    return () => { cancelled = true; window.clearTimeout(timer); };
  }, [view.mediaEpoch, view.connected, view.player.idle]);

  // Real frame-rate sampling, once per second while playing and while the badge
  // is visible. `estimated-frame-number` is differenced inside the backend, so
  // each reply is "frames presented in the last second" — exactly the number
  // that has to dip when a scene stutters.
  useEffect(() => {
    if (!isTauri() || !showFps) {
      setFrameStats({ fps: 0, dropped: 0, decoderDropped: 0, sampled: false });
      return;
    }
    if (libraryOpen || view.player.idle || !view.connected) {
      setFrameStats({ fps: 0, dropped: 0, decoderDropped: 0, sampled: false });
      return;
    }
    let cancelled = false;
    // A new file restarts mpv's frame counter: drop the old baseline, otherwise
    // the first sample of an episode would compare against the previous one.
    void invoke("playback_metrics_reset").catch(() => {});
    let timer = 0;
    const tick = () => {
      void invoke<{
        fps: number;
        dropped: number;
        decoderDropped: number;
        containerFps: number;
        sampled: boolean;
      }>("playback_metrics")
        .then((metrics) => {
          if (cancelled || !metrics) return;
          setFrameStats({
            fps: metrics.fps,
            dropped: metrics.dropped,
            decoderDropped: metrics.decoderDropped,
            sampled: metrics.sampled,
          });
        })
        .catch(() => {});
      timer = window.setTimeout(tick, 1000);
    };
    timer = window.setTimeout(tick, 1000);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [showFps, libraryOpen, view.connected, view.player.idle, view.mediaEpoch]);

  // mpv's OSC fullscreen button and double-click go through Rust; keep the
  // header button and the sidebar in sync.
  useEffect(() => {
    if (!isTauri()) return;
    let stop: (() => void) | undefined;
    void listen<boolean>("fullscreen-changed", (event) => {
      enterFullscreenUi(Boolean(event.payload));
    })
      .then((unlisten) => { stop = unlisten; })
      .catch(() => {});
    return () => stop?.();
  }, [enterFullscreenUi]);

  // OpenList kernel update notice from the launch-time update check. Payload is
  // "start|<version>" (updating) or "done|<version>" (ready). Each shows for 5s
  // with no button; a new notice replaces the old timer.
  useEffect(() => {
    if (!isTauri()) return;
    let stop: (() => void) | undefined;
    const show = (message: string) => {
      setUpdateToast(message);
      if (updateToastTimer.current !== null) window.clearTimeout(updateToastTimer.current);
      updateToastTimer.current = window.setTimeout(() => {
        updateToastTimer.current = null;
        setUpdateToast(null);
      }, 5000);
    };
    void listen<string>("openlist-update-toast", (event) => {
      const [state] = (event.payload ?? "").split("|");
      if (state === "start") show("正在更新 OpenList 内核，请稍等几分钟…");
      else if (state === "done") show("OpenList 内核已就绪，可以放心观影了");
    })
      .then((unlisten) => { stop = unlisten; })
      .catch(() => {});
    return () => stop?.();
  }, []);

  // Global Ctrl+A (registered as an OS hotkey in Rust) toggles always-on-top.
  // Listened here at the App root so it works on EVERY page — library home,
  // player, settings, dialogs — not just while a video is playing.
  useEffect(() => {
    if (!isTauri()) return;
    let stop: (() => void) | undefined;
    void listen("toggle-ontop", () => {
      toggleOnTopRef.current();
    })
      .then((unlisten) => { stop = unlisten; })
      .catch(() => {});
    return () => stop?.();
  }, []);

  // Keep the PiP flag in sync if the backend ever changes it on its own.
  useEffect(() => {
    if (!isTauri()) return;
    let stop: (() => void) | undefined;
    void listen<boolean>("pip-changed", (event) => {
      const on = Boolean(event.payload);
      pipRef.current = on;
      setPip(on);
    })
      .then((unlisten) => { stop = unlisten; })
      .catch(() => {});
    return () => stop?.();
  }, []);

  // Ctrl + main-row +/- steps the PiP window size in small increments. The
  // native hook emits this only while PiP is active, so normal playback is
  // untouched (numpad +/- remains the volume control).
  useEffect(() => {
    if (!isTauri()) return;
    let stop: (() => void) | undefined;
    const STEP = 40;
    void listen<number>("pip-resize", (event) => {
      if (!pipRef.current) return;
      const dir = event.payload >= 0 ? 1 : -1;
      const win = getCurrentWindow();
      void win.innerSize().then((size) => {
        const scale = window.devicePixelRatio || 1;
        // PiP never shrinks below its default size (900x560 logical): that is
        // the size the user confirmed stretches the picture cleanly. Ctrl+-
        // is a no-op at the floor, Ctrl++ only grows from there.
        const MIN_W = 900;
        const MIN_H = 560;
        const curW = Math.round(size.width / scale);
        const curH = Math.round(size.height / scale);
        const nextW = Math.max(MIN_W, curW + dir * STEP);
        const nextH = Math.max(MIN_H, curH + dir * STEP * (MIN_H / MIN_W));
        void win.setSize(new LogicalSize(nextW, nextH)).catch(() => {});
      }).catch(() => {});
    })
      .then((unlisten) => { stop = unlisten; })
      .catch(() => {});
    return () => { stop?.(); };
  }, []);

  // Dragging the mini player back up to (roughly) full screen leaves PiP and
  // restores whatever mode the user came from. Tauri's resize event reports the
  // physical inner size; compare against the current monitor's work area.
  useEffect(() => {
    if (!isTauri()) return;
    let stop: (() => void) | undefined;
    const check = async () => {
      if (!pipRef.current) return;
      try {
        const win = getCurrentWindow();
        const size = await win.innerSize();
        const factor = await win.scaleFactor();
        // innerSize is in physical pixels; screen.availWidth/Height are CSS
        // pixels, so scale them to the same unit before comparing.
        const sw = window.screen.availWidth * factor;
        const sh = window.screen.availHeight * factor;
        const widthRatio = size.width / sw;
        const heightRatio = size.height / sh;
        // ~92% on both axes means "the user filled the screen" — leave PiP.
        if (widthRatio >= 0.92 && heightRatio >= 0.92) {
          await exitPip();
        }
      } catch {
        // Best-effort only; the ◀ button always remains available.
      }
    };
    void getCurrentWindow().onResized(() => { void check(); })
      .then((unlisten) => { stop = unlisten; })
      .catch(() => {});
    return () => stop?.();
  }, [exitPip]);

  // Native video clicks (mpv draws straight into the host window, so it never
  // sees them): single click pauses, double click toggles fullscreen.
  useEffect(() => {
    if (!isTauri()) return;
    const stops: (() => void)[] = [];
    void listen("video-click", () => {
      if (window.localStorage.getItem("brushplayer.mouseClickPause") === "off") return;
      void runCommand("toggle_pause");
    })
      .then((unlisten) => stops.push(unlisten))
      .catch(() => {});
    void listen("video-double-click", () => {
      // In PiP, a double click means "back to the previous mode" rather than
      // toggling fullscreen on the tiny window.
      if (pipRef.current) void exitPip();
      else void toggleFullscreen();
    })
      .then((unlisten) => stops.push(unlisten))
      .catch(() => {});
    // Global hotkeys caught by the low-level keyboard hook: they work while the
    // native picture window owns the keyboard, where the webview listener above
    // never fires. Ctrl+Shift+Up/Down switch file, Ctrl+Q flips fill-screen.
    void listen<string>("player-shortcut", (event) => {
      const action = event.payload;
      if (action === "playlist-prev") void invoke("playlist_step", { direction: "prev" }).catch(() => {});
      else if (action === "playlist-next") void invoke("playlist_step", { direction: "next" }).catch(() => {});
      else if (action === "toggle-fill") toggleFillRef.current?.();
    })
      .then((unlisten) => stops.push(unlisten))
      .catch(() => {});
    void listen("video-activity", () => wakeControls())
      .then((unlisten) => stops.push(unlisten))
      .catch(() => {});
    void listen("video-escape", () => {
      if (pipRef.current) void exitPip();
      else if (fullscreen) void toggleFullscreen();
    })
      .then((unlisten) => stops.push(unlisten))
      .catch(() => {});
    void listen("video-menu-dismiss", () => {
      setTrackMenu(null);
      setVideoMenuOpen(false);
      setEqMenuOpen(false);
    })
      .then((unlisten) => stops.push(unlisten))
      .catch(() => {});
    const onMove = () => wakeControls();
    // Esc always leaves fullscreen, including when the webview has focus.
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape" && pipRef.current) {
        event.preventDefault();
        void exitPip();
      } else if (event.key === "Escape" && fullscreen) {
        event.preventDefault();
        void toggleFullscreen();
      }
    };
    window.addEventListener("mousemove", onMove);
    document.addEventListener("keydown", onKey);
    return () => {
      for (const stop of stops) stop();
      window.removeEventListener("mousemove", onMove);
      document.removeEventListener("keydown", onKey);
    };
  }, [runCommand, toggleFullscreen, wakeControls, fullscreen, exitPip]);

  const leavePlayer = useCallback(() => {
    playbackStarted.current = false;
    queueOpened.current = false;
    if (returnTimer.current !== null) {
      window.clearTimeout(returnTimer.current);
      returnTimer.current = null;
    }
    void invoke("player_video_hide").catch(() => {});
    if (fullscreen) {
      void invoke("set_window_fullscreen", { on: false }).catch(() => {});
      setFullscreen(false);
      setControlsIdle(false);
      void invoke("set_video_cursor_hidden", { hidden: false }).catch(() => {});
    }
    setLibraryOpen(true);
    void invoke("stop_playback").catch(() => {});
  }, [fullscreen]);

  const toggleSidebar = (tab: SidebarTab) => {
    if (sidebarOpen && sidebarTab === tab) { setSidebarOpen(false); sidebarAutoOpened.current = false; }
    else { setSidebarTab(tab); setSidebarOpen(true); sidebarAutoOpened.current = false; }
  };

  // Latest values for the right-edge listener, which must not re-subscribe on
  // every sidebar toggle (that would miss the event exactly while it matters).
  const sidebarOpenRef = useRef(sidebarOpen);
  sidebarOpenRef.current = sidebarOpen;
  fullscreenRef.current = fullscreen;

  // PotPlayer-style right-edge playlist. Only active in fullscreen, and only a
  // panel this code opened is retracted when the pointer leaves it.
  useEffect(() => {
    if (!isTauri()) return;
    let stop: (() => void) | undefined;
    void listen<boolean>("video-right-hover", (event) => {
      if (!fullscreenRef.current) return;
      if (event.payload) {
        if (!sidebarOpenRef.current) {
          sidebarAutoOpened.current = true;
          setSidebarTab("playlist");
          setSidebarOpen(true);
        }
      } else if (sidebarAutoOpened.current) {
        sidebarAutoOpened.current = false;
        setSidebarOpen(false);
      }
    })
      .then((unlisten) => { stop = unlisten; })
      .catch(() => {});
    return () => stop?.();
  }, []);

  // Leaving fullscreen must not leave the auto panel behind.
  useEffect(() => {
    if (!fullscreen && sidebarAutoOpened.current) {
      sidebarAutoOpened.current = false;
      setSidebarOpen(false);
    }
  }, [fullscreen]);

  // Library actions.
  const playHistoryEntry = (path: string) => {
    reloadGuard.current = Date.now() + 8000;
    return historyWrites.current.then(() => runCommand("history_play", { path }));
  };
  const removeHistoryEntry = (path: string) => {
    void invoke("history_remove", { path })
      .then(() => setHistory((entries) => entries.filter((entry) => entry.path !== path)))
      .catch(reportLibraryError);
  };
  const clearHistory = () => {
    void invoke("history_clear").then(() => setHistory([])).catch(reportLibraryError);
  };
  const addBookmark = () => {
    if (!state.mediaPath || state.idle) return;
    const media = { generation: view.generation, mediaEpoch: view.mediaEpoch };
    void invoke<Bookmark>("bookmark_add", {
      path: state.mediaPath, time: state.position, title: state.mediaTitle || state.fileName || state.mediaPath,
    }).then((bookmark) => {
      if (sameMedia(media, viewRef.current)) setBookmarks((list) => [...list, bookmark].sort((a, b) => a.time - b.time));
    }).catch(reportLibraryError);
  };
  const removeBookmark = (id: number) => {
    void invoke("bookmark_remove", { id })
      .then(() => setBookmarks((list) => list.filter((bookmark) => bookmark.id !== id)))
      .catch(reportLibraryError);
  };
  const clearBookmarks = () => {
    if (!state.mediaPath) return;
    const path = state.mediaPath;
    void invoke("bookmark_clear", { path }).then(() => {
      if (viewRef.current.player.mediaPath === path) setBookmarks([]);
    }).catch(reportLibraryError);
  };

  const submitUrl = () => {
    const trimmed = urlInput.trim();
    if (!trimmed) return;
    // IINA OpenURLWindowController: default missing scheme to http://.
    const url = /^[a-zA-Z][a-zA-Z0-9+.-]*:\/\//.test(trimmed) ? trimmed : `http://${trimmed}`;
    setUrlOpen(false);
    setUrlInput("");
    void runCommand("open_url", { url });
  };

  // Keyboard actions (keymap ported from IINA's default input.conf).
  const handleKeyAction = useCallback(({ command, args }: { command: string; args?: string[] }) => {
    if (command === "toggle_pause") runCommand("toggle_pause");
    else if (command === "seek_relative") {
      const requested = Number(args?.[0]);
      const direction = Number.isFinite(requested) && requested < 0 ? -1 : 1;
      queueRelativeSeek(direction * seekStep);
    }
    else if (command === "set_property") runCommand("set_property", { name: args?.[0], value: args?.[1] });
    else if (command === "screenshot") runCommand("screenshot");
    else if (command === "playlist_prev") void invoke("playlist_step", { direction: "prev" }).catch(() => {});
    else if (command === "playlist_next") void invoke("playlist_step", { direction: "next" }).catch(() => {});
    else if (command === "toggle_fill") toggleFill();
    else if (command === "send_command") runCommand("send_command", { args: args ?? [] });
  }, [queueRelativeSeek, runCommand, seekStep, toggleFill]);

  // Native popups (subtitle/audio track menus, dialogs) cannot paint above the
  // mpv child window, so the picture is hidden while one is open — otherwise
  // the menu's last rows are clipped behind the video.
  const anyMenuOpen = trackMenu !== null || videoMenuOpen || eqMenuOpen;

  // Clicking anywhere outside a track menu closes it (and the picture comes
  // back) without pausing: video clicks are gated while a menu is open.
  useEffect(() => {
    if (!anyMenuOpen) return;
    const onPointerDown = (event: PointerEvent) => {
      const target = event.target as HTMLElement | null;
      if (target?.closest(".tm-menu") || target?.closest(".menu-anchor")) return;
      setTrackMenu(null);
      setVideoMenuOpen(false);
      setEqMenuOpen(false);
    };
    document.addEventListener("pointerdown", onPointerDown, true);
    return () => document.removeEventListener("pointerdown", onPointerDown, true);
  }, [anyMenuOpen]);

  // While a popup is open, video clicks must not pause or toggle fullscreen.
  useEffect(() => {
    if (!isTauri()) return;
    const clickable = !anyMenuOpen && !libraryOpen && !view.player.idle && view.connected
      && !settingsOpen && !aboutOpen && !urlOpen;
    if (!clickable) {
      void invoke("set_video_clicks_enabled", { enabled: false }).catch(() => {});
      return;
    }
    const timer = window.setTimeout(() => {
      void invoke("set_video_clicks_enabled", { enabled: true }).catch(() => {});
    }, 260);
    return () => window.clearTimeout(timer);
  }, [anyMenuOpen, libraryOpen, view.player.idle, view.connected, settingsOpen, aboutOpen, urlOpen]);

  // Keep the native mpv child HWND on the video rectangle. The webview owns
  // the chrome (and the playlist sidebar); mpv only owns the picture.
  const panscanRef = useRef<string>("");
  // Last hole handed to the native window ("x,y,w,h" or ""), so it is only
  // re-sent when it actually changes.
  const holeRef = useRef<string>("");
  useEffect(() => {
    if (!isTauri()) return;
    // Only hide the native picture when the player itself is not on screen.
    // Every popup — track/video menus, About, Settings, Open URL — must leave
    // the picture untouched: the mpv child HWND sits above the webview, so the
    // correct fix is to cut a hole for the dialog (below) instead of hiding or
    // parking the picture. Hiding/parking blanks the movie, which looks like a
    // broken player when any control is opened in picture-in-picture.
    if (libraryOpen || view.player.idle || view.error) {
      void invoke("player_video_hide").catch(() => {});
      return;
    }
    let cancelled = false;
    let frame = 0;
    // Modal cards (About / Settings / Open URL) share `.about-dialog`, so one
    // selector covers them all just like the small track/video menus.
    const dialogOpen = urlOpen || aboutOpen || settingsOpen;
    // The child HWND is a native window, so it needs the exact webview
    // rectangle in device pixels. A zero-sized rectangle (during a layout
    // transition) would park it at 0x0 and leave a black picture with sound
    // still playing, so keep re-measuring until the area is laid out.
    const update = () => {
      if (cancelled) return;
      const area = videoAreaRef.current;
      if (!area) return;
      const rect = area.getBoundingClientRect();
      if (rect.width < 80 || rect.height < 60) {
        frame = requestAnimationFrame(update);
        return;
      }
      const scale = window.devicePixelRatio || 1;
      const sidebar = sidebarOpen ? 280 : 0;
      const width = Math.max(320, rect.width - sidebar);
      const height = Math.max(180, rect.height);
      const originX = rect.left;
      const originY = rect.top;
      // Popups are webview content drawn *under* the native picture window, and
      // the picture must not move when one opens: every menu used to shrink the
      // video to free the strip it covered, which shifted the movie on every
      // click. Instead the picture keeps its exact size and a hole is cut out of
      // the native window where the popup sits, so only that rectangle gives way.
      // About / Settings / Open URL work the same way — the movie keeps playing
      // behind a transparent cut-out, so no control ever blanks the picture.
      // "去黑边" is the only thing allowed to crop the picture. It used to zoom
      // any picture narrower than the player area to the full width even with
      // the switch off, so the setting could never be turned off: the video kept
      // losing its top and bottom on every new file.
      const panscan = fillScreen ? "1" : "0";
      if (panscanRef.current !== panscan) {
        panscanRef.current = panscan;
        void invoke("set_property", { name: "panscan", value: panscan }).catch(() => {});
      }
      const boundsWidth = Math.round(width * scale);
      const boundsHeight = Math.max(180, Math.round(height * scale));
      void invoke("player_video_bounds", {
        x: Math.round(originX * scale),
        y: Math.round(originY * scale),
        width: boundsWidth,
        height: boundsHeight,
        fill: fillScreen,
      });
      // Hole for the open popup, in device pixels relative to the video window.
      // Clipped to the window so an oversized menu cannot ask for a region the
      // native window does not own.
      let hole: { x: number; y: number; width: number; height: number } | null = null;
      if (anyMenuOpen || dialogOpen) {
        // `.about-dialog` is the shared card class of About, Settings and
        // Open URL; cutting it out shows the dialog while the movie stays put.
        // IMPORTANT: pick the *visible* popup. querySelector returns the first
        // match in DOM order, which can be a closed menu that still occupies
        // layout — cutting a hole there punches the picture in the wrong spot
        // (e.g. over the subtitles) while the real menu stays hidden under the
        // video. offsetParent is null for display:none / detached elements.
        const candidates = Array.from(
          document.querySelectorAll<HTMLElement>(
            ".vsm-menu, .tm-menu, .veq-menu, .about-dialog",
          ),
        );
        const popup = candidates.find((element) => {
          if (element.offsetParent === null) return false;
          const style = getComputedStyle(element);
          return style.visibility !== "hidden" && style.display !== "none";
        });
        const popupRect = popup?.getBoundingClientRect();
        if (popupRect && popupRect.width > 1 && popupRect.height > 1) {
          const pad = 6;
          const left = Math.round((popupRect.left - originX) * scale) - pad;
          const top = Math.round((popupRect.top - originY) * scale) - pad;
          const right = Math.round((popupRect.right - originX) * scale) + pad;
          const bottom = Math.round((popupRect.bottom - originY) * scale) + pad;
          const x0 = Math.max(0, left);
          const y0 = Math.max(0, top);
          const x1 = Math.min(boundsWidth, right);
          const y1 = Math.min(boundsHeight, bottom);
          if (x1 > x0 && y1 > y0) {
            hole = { x: x0, y: y0, width: x1 - x0, height: y1 - y0 };
          }
        }
      }
      const holeKey = hole ? `${hole.x},${hole.y},${hole.width},${hole.height}` : "";
      if (holeKey !== holeRef.current) {
        holeRef.current = holeKey;
        void invoke("player_video_hole", {
          x: hole?.x ?? 0,
          y: hole?.y ?? 0,
          width: hole?.width ?? 0,
          height: hole?.height ?? 0,
          enabled: hole !== null,
        }).catch(() => {});
      }
      void invoke("player_video_show").catch(() => {});
    };
    frame = requestAnimationFrame(update);
    const settle = window.setTimeout(update, 180);
    // Menus grow when their async content arrives (the track list is fetched
    // after opening), so the hole has to follow their final size.
    const popupObserver = (anyMenuOpen || dialogOpen) && typeof ResizeObserver !== "undefined"
      ? new ResizeObserver(() => update())
      : null;
    const popupNode = (anyMenuOpen || dialogOpen)
      ? document.querySelector<HTMLElement>(
          ".vsm-menu, .tm-menu, .veq-menu, .about-dialog",
        )
      : null;
    if (popupNode && popupObserver) popupObserver.observe(popupNode);
    window.addEventListener("resize", update);
    const area = videoAreaRef.current;
    const observer = area ? new ResizeObserver(update) : null;
    if (area && observer) observer.observe(area);
    return () => {
      cancelled = true;
      window.clearTimeout(settle);
      cancelAnimationFrame(frame);
      window.removeEventListener("resize", update);
      observer?.disconnect();
      popupObserver?.disconnect();
      // A stale hole would keep a rectangle of the picture transparent forever.
      if (holeRef.current !== "") {
        holeRef.current = "";
        void invoke("player_video_hole", {
          x: 0, y: 0, width: 0, height: 0, enabled: false,
        }).catch(() => {});
      }
    };
  }, [libraryOpen, sidebarOpen, anyMenuOpen, urlOpen, aboutOpen, fullscreen, controlsIdle, view.generation, view.mediaEpoch, view.connected, view.player.idle, view.error, view.player.videoAspect, fillScreen, settingsOpen]);

  return (
    <div className="app">
      {/* Keep the library mounted while mpv is open. Closing the mpv window
          reveals the same server / folder / scroll position instead of
          resetting the user to Home. */}
      <div className={`library-layer ${libraryOpen ? "active" : "hidden"}`} aria-hidden={!libraryOpen}>
        <LibraryScreen
          key={posterEpoch}
          playerActive={view.connected && !view.player.idle}
          onPlayServer={playServer}
          onPlayHistory={playHistory}
          onShowPlayer={() => setLibraryOpen(false)}
          onWarmPlayer={warmPlayer}
          libraryEpoch={libraryEpoch}
          returnTarget={returnTarget}
        />
      </div>

      {!libraryOpen && (
        <div className={`player-layer ${fullscreen ? "fullscreen" : ""} ${pip ? "pip" : ""} ${controlsIdle ? "controls-idle" : ""}`}>
      {fullscreen ? (
        <header className="player-fs-bar">
          <button
            type="button"
            className="player-fs-exit"
            onClick={() => void toggleFullscreen()}
            title={t("player.exit.fullscreen")}
            aria-label={t("player.exit.fullscreen")}
          >
            <svg viewBox="0 0 24 24" aria-hidden="true">
              <path d="M15 5 L8 12 L15 19" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" />
            </svg>
          </button>
          {showFps && (
          <FpsBadge
            fps={frameStats.fps}
            declaredFps={state.videoFps}
            dropped={frameStats.dropped}
            decoderDropped={frameStats.decoderDropped}
            sampled={frameStats.sampled}
          />
        )}
        </header>
      ) : (
      <header className="player-header">
        <button
          type="button"
          className="player-back"
          onClick={() => { if (pip) void exitPip(); else leavePlayer(); }}
          title={pip ? t("controls.pip-exit") : t("player.external.back")}
        >
          <svg viewBox="0 0 24 24" aria-hidden="true">
            <path d="M15 5 L8 12 L15 19" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" />
          </svg>
          <span>{pip ? t("controls.pip-exit") : t("player.external.back")}</span>
        </button>
        {!pip && (
        <button
          type="button"
          className={`player-back ${fullscreen ? "active" : ""}`}
          onClick={() => void toggleFullscreen()}
          title={fullscreen ? t("player.exit.fullscreen") : t("player.fullscreen")}
        >
          <svg viewBox="0 0 24 24" aria-hidden="true">
            {fullscreen ? (
              <path d="M9 4 V9 H4 M15 4 V9 H20 M9 20 V15 H4 M15 20 V15 H20" fill="none" stroke="currentColor" strokeWidth="1.7" strokeLinecap="round" strokeLinejoin="round" />
            ) : (
              <path d="M4 9 V4 H9 M20 9 V4 H15 M4 15 V20 H9 M20 15 V20 H15" fill="none" stroke="currentColor" strokeWidth="1.7" strokeLinecap="round" strokeLinejoin="round" />
            )}
          </svg>
          <span>{fullscreen ? t("player.exit.fullscreen") : t("player.fullscreen")}</span>
        </button>
        )}
        <div className="player-header-copy">
          <strong>{readableFileName(state.mediaTitle || state.fileName) || t("player.open-hint")}</strong>
          {state.playlistCount > 1 && (
            <small>
              {t("player.external.queue")} · {Math.max(state.playlistPos, 0) + 1}/{state.playlistCount}
            </small>
          )}
        </div>
        {showFps && (
          <FpsBadge
            fps={frameStats.fps}
            declaredFps={state.videoFps}
            dropped={frameStats.dropped}
            decoderDropped={frameStats.decoderDropped}
            sampled={frameStats.sampled}
          />
        )}
      </header>
      )}
      <KeyboardHandler
        enabled={!aboutOpen && !settingsOpen && !urlOpen}
        onAction={handleKeyAction}
        onTogglePlaylist={() => toggleSidebar("playlist")}
      />

      <div
        className="video-area"
        ref={videoAreaRef}
        onDoubleClick={(event) => {
          // Double clicks are handled by the native hook over the picture; this
          // only covers clicks that reach the webview (letterbox bars).
          if ((event.target as HTMLElement).closest(".player-error")) return;
        }}
      >
        {stutterToast && (
          <div className="player-stutter-toast" role="status">
            <span>检测到播放卡顿，已记录诊断信息。可在「设置 → 日志」中导出。</span>
            <button type="button" onClick={() => setStutterToast(false)} aria-label="关闭卡顿提示">×</button>
          </div>
        )}
        {updateToast && (
          <div className="player-update-toast" role="status">{updateToast}</div>
        )}
        {danmakuToast && (
          <div className="player-update-toast" role="status" style={{ top: 48 }}>{danmakuToast}</div>
        )}
        {error && (
          <div
            className="player-error"
            role="alert"
            // Keep the banner clear of the sidebar when it is open.
            style={{ right: sidebarOpen ? 280 : 16 }}
            title={errorDetail ?? undefined}
          >
            <span className="player-error-text">{error}</span>
            <button
              type="button"
              className="player-error-dismiss"
              onClick={dismissError}
              aria-label={t("panel.cancel")}
              title={t("panel.cancel")}
            >
              <svg viewBox="0 0 24 24" aria-hidden="true">
                <line x1="6" y1="6" x2="18" y2="18" />
                <line x1="18" y1="6" x2="6" y2="18" />
              </svg>
            </button>
          </div>
        )}
        {!view.connected && !error && <div className="connection-status" role="status">{t("player.open-hint")}</div>}
        {state.idle && (
          <div className="empty-state" onClick={() => runCommand("open_file_dialog")} style={{ cursor: "pointer" }}>
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.5">
              <rect x="2" y="5" width="20" height="14" rx="2" />
              <polygon points="10,9 16,12 10,15" fill="currentColor" />
            </svg>
            <div className="hint">{t("player.open-hint")}</div>
          </div>
        )}

        <Sidebar
          open={sidebarOpen}
          tab={sidebarTab}
          onTabChange={setSidebarTab}
          onClose={() => setSidebarOpen(false)}
        >
          {sidebarTab === "playlist" && (
            <PlaylistPanel
              visible
              embedded
              entries={state.playlist}
              onPlay={playPlaylistIndex}
              onPreload={preloadPlaylistEntry}
              onRemove={removePlaylistIndex}
              onClear={clearPlaylist}
              onShuffle={shufflePlaylist}
              loopFile={state.loopFile}
              loopPlaylist={state.loopPlaylist}
              onLoop={setLoopMode}
            />
          )}
          {sidebarTab === "chapters" && (
            <ChaptersPanel
              embedded
              chapters={state.chapters}
              currentChapter={state.currentChapter}
              onSelect={selectChapter}
            />
          )}
          {sidebarTab === "history" && (
            <HistoryPanel
              entries={history}
              onPlay={playHistoryEntry}
              onRemove={removeHistoryEntry}
              onClear={clearHistory}
            />
          )}
          {sidebarTab === "bookmarks" && (
            <BookmarksPanel
              bookmarks={bookmarks}
              onAdd={addBookmark}
              onSelect={(time) => runCommand("seek", { position: time })}
              onRemove={removeBookmark}
              onClear={clearBookmarks}
            />
          )}
        </Sidebar>
      </div>

      <div className="control-bar">
        <div className="progress-row">
          <span className="time-label">{formatTime(effectivePosition)}</span>
          <div
            ref={trackRef}
            className="progress-track"
            role="slider"
            tabIndex={0}
            aria-label={t("controls.progress")}
            aria-valuemin={0}
            aria-valuemax={state.duration}
            aria-valuenow={Math.min(effectivePosition, state.duration)}
            aria-valuetext={`${formatTime(effectivePosition)} / ${formatTime(state.duration)}`}
            aria-disabled={!view.ready || state.idle || state.duration <= 0}
            onKeyDown={(event) => {
              if (event.ctrlKey || event.metaKey || event.altKey || !view.ready || state.idle || state.duration <= 0) return;
              const position = sliderValueAtKey(event.key, effectivePosition, 0, state.duration, 5);
              if (position === null) return;
              event.preventDefault();
              event.stopPropagation();
              void runCommand("seek", { position });
            }}
            onMouseDown={handleTrackMouseDown}
            onMouseMove={(event) => {
              if (state.duration <= 0) return;
              const rect = event.currentTarget.getBoundingClientRect();
              if (rect.width <= 0) return;
              const fraction = Math.min(Math.max((event.clientX - rect.left) / rect.width, 0), 1);
              setHoverSeek({ fraction, seconds: fraction * state.duration });
            }}
            onMouseLeave={() => setHoverSeek(null)}
          >
            <div className="progress-bg">
              <div className="progress-fill" style={{ width: `${progress * 100}%` }} />
            </div>
            {state.abLoopA !== null && state.duration > 0 && (
              <div className="ab-marker" style={{ left: `${(state.abLoopA / state.duration) * 100}%` }} title="A" />
            )}
            {state.abLoopB !== null && state.duration > 0 && (
              <div className="ab-marker" style={{ left: `${(state.abLoopB / state.duration) * 100}%` }} title="B" />
            )}
            <div className="progress-knob" style={{ left: `${progress * 100}%` }} />
            {hoverSeek && (
              <span
                className="seek-time"
                style={{ left: `${hoverSeek.fraction * 100}%` }}
                aria-live="off"
              >
                {formatTime(hoverSeek.seconds)}
              </span>
            )}
          </div>
          <span className="time-label dim">{formatTime(state.duration)}</span>
        </div>

        <div className="button-row">
          <button className="tool-btn" onClick={() => runCommand("open_file_dialog")} title={t("menu.open")}>
            <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M3 7 Q3 5 5 5 H9.5 L11.5 7 H19 Q21 7 21 9 V17 Q21 19 19 19 H5 Q3 19 3 17 Z" fill="none" stroke="currentColor" strokeWidth="1.6" strokeLinejoin="round" /></svg>
          </button>
          <button className="tool-btn" onClick={() => sendMpv(["playlist-prev", "weak"])} disabled={state.playlistCount < 2 || !view.ready} title={t("menu.previous")}>
            <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M5 5 V19 M19 5 L10 12 L19 19 Z" fill="currentColor" stroke="none" /></svg>
          </button>
          <button
            className={`play-btn ${!state.paused ? "playing" : ""}`}
            onClick={togglePlay}
            disabled={state.idle || !view.ready}
            title={state.idle || state.paused ? t("controls.play") : t("controls.pause")}
          >
            {state.idle || state.paused ? (
              <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M7 5 L19 12 L7 19 Z" fill="currentColor" stroke="none" /></svg>
            ) : (
              <svg viewBox="0 0 24 24" aria-hidden="true"><rect x="6" y="5" width="4" height="14" rx="1" fill="currentColor" /><rect x="14" y="5" width="4" height="14" rx="1" fill="currentColor" /></svg>
            )}
          </button>
          <button className="tool-btn" onClick={() => sendMpv(["playlist-next", "weak"])} disabled={state.playlistCount < 2 || !view.ready} title={t("menu.next")}>
            <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M19 5 V19 M5 5 L14 12 L5 19 Z" fill="currentColor" stroke="none" /></svg>
          </button>
          <button className="tool-btn" onClick={() => runCommand("stop_playback")} disabled={state.idle || !view.ready} title={t("menu.stop")}>
            <svg viewBox="0 0 24 24" aria-hidden="true"><rect x="6" y="6" width="12" height="12" rx="1.5" fill="currentColor" stroke="none" /></svg>
          </button>
          {/* Seek pair, kept adjacent: these two are used constantly and used to
              be split apart by the restart button. The old glyphs were two arcs,
              which read as "refresh" and were indistinguishable from the
              restart arrow next to them. Double chevrons are unambiguous. */}
          <button className="tool-btn" onClick={() => seekRelative(-seekStep)} title={`${t("menu.step-backward")} ${seekStep}s`}>
            <svg viewBox="0 0 24 24" aria-hidden="true">
              <path d="M11 6 L4 12 L11 18 Z M20 6 L13 12 L20 18 Z" fill="currentColor" stroke="none" />
            </svg>
          </button>
          <button className="tool-btn" onClick={() => seekRelative(seekStep)} title={`${t("menu.step-forward")} ${seekStep}s`}>
            <svg viewBox="0 0 24 24" aria-hidden="true">
              <path d="M13 6 L20 12 L13 18 Z M4 6 L11 12 L4 18 Z" fill="currentColor" stroke="none" />
            </svg>
          </button>
          <button
            className="tool-btn"
            onClick={() => runCommand("seek", { position: 0 })}
            disabled={state.idle || !view.ready}
            title={t("controls.restart")}
          >
            {/* Three-quarter arc with a filled head: the only circular glyph left
                in the row, so it cannot be confused with seeking any more. */}
            <svg viewBox="0 0 24 24" aria-hidden="true">
              <path d="M12 4 A8 8 0 1 1 4 12" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" />
              <path d="M12 0.9 L12 7.1 L7.6 4 Z" fill="currentColor" stroke="none" />
            </svg>
          </button>
          {/* Frame stepping: outline style, so it reads as a different class of
              action from the filled episode/seek glyphs. */}
          <button className="tool-btn" onClick={() => sendMpv(["frame-back-step"])} disabled={state.idle || !view.ready || state.paused === false} title={t("menu.frame-back-step")}>
            <svg viewBox="0 0 24 24" aria-hidden="true">
              <path d="M15 5 V19" fill="none" stroke="currentColor" strokeWidth="1.7" strokeLinecap="round" />
              <path d="M13 6.5 L6.5 12 L13 17.5 Z" fill="none" stroke="currentColor" strokeWidth="1.7" strokeLinejoin="round" />
            </svg>
          </button>
          <button className="tool-btn" onClick={() => sendMpv(["frame-step"])} disabled={state.idle || !view.ready} title={t("menu.frame-step")}>
            <svg viewBox="0 0 24 24" aria-hidden="true">
              <path d="M9 5 V19" fill="none" stroke="currentColor" strokeWidth="1.7" strokeLinecap="round" />
              <path d="M11 6.5 L17.5 12 L11 17.5 Z" fill="none" stroke="currentColor" strokeWidth="1.7" strokeLinejoin="round" />
            </svg>
          </button>
          <button
            className={`tool-btn ${abLoopActive ? "active" : ""}`}
            onClick={toggleAbLoop}
            disabled={state.idle || !view.ready}
            title={t("menu.ab-loop")}
          >
            AB
          </button>
          <button className="tool-btn" onClick={() => runCommand("screenshot")} disabled={state.idle || !view.ready} title={t("menu.screenshot")}>
            <svg viewBox="0 0 24 24" aria-hidden="true">
              <path d="M4 8 H8 L10 5 H14 L16 8 H20 V19 H4 Z" fill="none" stroke="currentColor" strokeWidth="1.6" strokeLinejoin="round" />
              <circle cx="12" cy="13" r="3.4" fill="none" stroke="currentColor" strokeWidth="1.6" />
            </svg>
          </button>

          <div className="spacer" />

          <span
            className={`speed-label ${state.speed !== 1 ? "active" : ""}`}
            onClick={() => {
              const speeds = [0.5, 0.75, 1, 1.25, 1.5, 2];
              const idx = speeds.indexOf(state.speed);
              const next = speeds[(idx + 1) % speeds.length];
              setSpeed(next);
            }}
            title={t("controls.speed")}
          >
            {state.speed === 1 ? "1×" : `${state.speed}×`}
          </span>

          <span className="menu-anchor">
            <button className="tool-btn" onClick={() => {
                const opening = trackMenu !== "audio";
                setTrackMenu(opening ? "audio" : null);
                if (opening) {
                  setMenuTracks(null);
                  void invoke<unknown>("live_tracks")
                    .then((value) => {
                      const parsed = parseTrackList(value);
                      setMenuTracks(parsed);
                      // Keep the real track list in the log: this is what mpv
                      // reports for files whose subtitles look "unnamed".
                      void invoke("ui_log", {
                        message: `subtitle menu: ${JSON.stringify(
                          parsed
                            .filter((track) => track.type === "sub")
                            .map((track) => ({
                              id: track.id,
                              title: track.title,
                              lang: track.lang,
                              codec: track.codec,
                            })),
                        )}`,
                      }).catch(() => {});
                    })
                    .catch(() => {});
                }
              }} disabled={!view.ready} title={t("panel.tracks.audio")}>
              <svg viewBox="0 0 24 24" aria-hidden="true">
                <path d="M4 13 Q4 5 12 5 Q20 5 20 13" fill="none" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" />
                <rect x="3" y="13" width="4" height="7" rx="1.6" fill="none" stroke="currentColor" strokeWidth="1.6" />
                <rect x="17" y="13" width="4" height="7" rx="1.6" fill="none" stroke="currentColor" strokeWidth="1.6" />
              </svg>
            </button>
            {trackMenu === "audio" && (
              <TrackMenu
                kind="audio"
                tracks={menuTracks && menuTracks.some((track) => track.type === "audio") ? menuTracks : state.tracks}
                currentId={state.audioTrackId}
                onSelect={(track) => selectTrack("audio", track)}
                onClose={() => { setTrackMenu(null); setMenuTracks(null); }}
              />
            )}
          </span>
          <span className="menu-anchor">
            <button className={`tool-btn ${state.subtitleTrackId !== null ? "active" : ""}`} disabled={!view.ready || !subsReady} title={t("panel.tracks.subtitle")} onClick={() => {
                const opening = trackMenu !== "sub";
                setTrackMenu(opening ? "sub" : null);
                if (opening) {
                  setMenuTracks(null);
                  // Sidecars may still be downloading: ask for a refresh before
                  // reading the list, so a track that landed after the episode
                  // started is already there when the menu paints.
                  void invoke("subtitles_refresh").catch(() => {});
                  void invoke<unknown>("live_tracks")
                    .then((value) => {
                      const parsed = parseTrackList(value);
                      setMenuTracks(parsed);
                      // Keep the real track list in the log: this is what mpv
                      // reports for files whose subtitles look "unnamed".
                      void invoke("ui_log", {
                        message: `subtitle menu: ${JSON.stringify(
                          parsed
                            .filter((track) => track.type === "sub")
                            .map((track) => ({
                              id: track.id,
                              title: track.title,
                              lang: track.lang,
                              codec: track.codec,
                            })),
                        )}`,
                      }).catch(() => {});
                    })
                    .catch(() => {});
                }
              }}>
              CC
            </button>
            {trackMenu === "sub" && (
              <TrackMenu
                kind="sub"
                tracks={menuTracks && menuTracks.some((track) => track.type === "sub") ? menuTracks : state.tracks}
                currentId={state.subtitleTrackId}
                subPos={subPos}
                onSubPos={applySubPos}
                onSelect={(track) => selectTrack("sub", track)}
                onClose={() => { setTrackMenu(null); setMenuTracks(null); }}
              />
            )}
          </span>
          <button className="tool-btn" onClick={() => runCommand("open_subtitle_dialog")} disabled={state.idle || !view.ready} title={t("menu.load-subtitle")}>
            <svg viewBox="0 0 24 24" aria-hidden="true">
              <rect x="3" y="5" width="18" height="14" rx="2" fill="none" stroke="currentColor" strokeWidth="1.6" />
              <path d="M6 14 H10 M13 14 H18 M6 10.5 H18" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" />
            </svg>
          </button>
          <button
            className={`tool-btn ${danmakuOn ? "active" : ""}`}
            disabled={state.idle || !view.ready || danmakuBusy}
            title={t("danmaku.button")}
            onClick={() => {
              if (danmakuBusy) return;
              if (danmakuOn) {
                void invoke("clear_danmaku")
                  .then(() => { setDanmakuOn(false); setDanmakuToast(t("danmaku.off")); })
                  .catch((error) => setDanmakuToast(String(error)));
              } else {
                const title = state.mediaTitle || state.fileName;
                if (!title) { setDanmakuToast(t("danmaku.no-title")); return; }
                setDanmakuBusy(true);
                void invoke<string>("load_danmaku", { title })
                  .then((message) => { setDanmakuOn(true); setDanmakuToast(message); })
                  .catch((error) => setDanmakuToast(t("danmaku.failed") + " " + String(error)))
                  .finally(() => setDanmakuBusy(false));
              }
              if (danmakuToastTimer.current !== null) window.clearTimeout(danmakuToastTimer.current);
              danmakuToastTimer.current = window.setTimeout(() => setDanmakuToast(""), 4000);
            }}
          >
            <svg viewBox="0 0 24 24" aria-hidden="true">
              <path d="M4 6 H20 M4 10 H16 M4 14 H20 M4 18 H13" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" />
            </svg>
          </button>

          <span className="menu-anchor">
            <button className={`tool-btn ${videoMenuOpen ? "active" : ""}`} onClick={() => setVideoMenuOpen(!videoMenuOpen)} title={t("controls.video-settings")}>
              <svg viewBox="0 0 24 24" aria-hidden="true">
                <rect x="3" y="6" width="18" height="12" rx="1.8" fill="none" stroke="currentColor" strokeWidth="1.6" />
                <path d="M9 21 H15 M12 18 V21" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" />
              </svg>
            </button>
            {videoMenuOpen && (
              <VideoSettingsMenu
                aspectMode={state.aspectMode}
                rotation={state.rotation}
                hwdec={state.hwdec}
                fill={fillScreen}
                onToggleFill={setFillMode}
                onResetPicture={() => {
                  // "Default picture": exactly what the file carries. Goes
                  // through the same setter as Ctrl+Q so the stored preference
                  // and the picture cannot drift apart.
                  setFillMode(false);
                  appliedPicture.current = `${view.mediaEpoch}|false`;
                  void invoke("set_property", { name: "video-aspect-override", value: "-1" }).catch(() => {});
                  void invoke("set_property", { name: "panscan", value: "0" }).catch(() => {});
                  void invoke("set_property", { name: "video-rotate", value: "0" }).catch(() => {});
                }}
                autoFullscreen={autoFullscreen}
                onToggleAutoFullscreen={(next) => {
                  setAutoFullscreen(next);
                  window.localStorage.setItem("brushplayer.autoFullscreen", next ? "1" : "0");
                }}
                showFps={showFps}
                onToggleFps={(next) => {
                  setShowFps(next);
                  window.localStorage.setItem("brushplayer.showFps", next ? "1" : "0");
                }}
                subDelay={state.subDelay}
                onSubDelayStep={(delta) => {
                  // mpv rounds to milliseconds; keep two decimals so repeated
                  // 0.1 s presses do not drift into 0.30000000000000004.
                  const next = Math.round((state.subDelay + delta) * 100) / 100;
                  setProperty("sub-delay", String(next));
                }}
                onSubDelayReset={() => setProperty("sub-delay", "0")}
                onSetProperty={(name, value) => {
                  if (name === "video-aspect-override") {
                    appliedPicture.current = `${view.mediaEpoch}|${fillScreen}`;
                  }
                  setProperty(name, value);
                }}
                onClose={() => setVideoMenuOpen(false)}
              />
            )}
          </span>
          <span className="menu-anchor">
            <button className={`tool-btn ${eqMenuOpen ? "active" : ""}`} onClick={() => setEqMenuOpen(!eqMenuOpen)} title={t("controls.equalizer")}>
              <svg viewBox="0 0 24 24" aria-hidden="true">
                <path d="M5 4 V20 M12 4 V20 M19 4 V20" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" />
                <circle cx="5" cy="14" r="2.2" fill="currentColor" />
                <circle cx="12" cy="9" r="2.2" fill="currentColor" />
                <circle cx="19" cy="16" r="2.2" fill="currentColor" />
              </svg>
            </button>
            {eqMenuOpen && (
              <VideoEqMenu
                brightness={state.brightness}
                contrast={state.contrast}
                saturation={state.saturation}
                deinterlace={state.deinterlace}
                onSetProperty={(name, value) => {
                  if (name === "video-aspect-override") {
                    appliedPicture.current = `${view.mediaEpoch}|${fillScreen}`;
                  }
                  setProperty(name, value);
                }}
                onClose={() => setEqMenuOpen(false)}
              />
            )}
          </span>

          <div className="volume-control">
            <button className="tool-btn" onClick={toggleMute} title={state.muted ? t("controls.unmute") : t("controls.mute")}>
              {state.muted ? (
                <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M4 10 H8 L13 5 V19 L8 14 H4 Z" fill="currentColor" stroke="none" /><path d="M17 9 L21 15 M21 9 L17 15" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" /></svg>
              ) : (
                <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M4 10 H8 L13 5 V19 L8 14 H4 Z" fill="currentColor" stroke="none" /><path d="M16.5 9 A4.5 4.5 0 0 1 16.5 15 M19 7 A8 8 0 0 1 19 17" fill="none" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" /></svg>
              )}
            </button>
            <div
              className="volume-slider"
              role="slider"
              tabIndex={0}
              aria-label={t("controls.volume")}
              aria-valuemin={0}
              aria-valuemax={130}
              aria-valuenow={state.volume}
              aria-valuetext={`${Math.round(state.volume)}%`}
              aria-disabled={!view.ready}
              onKeyDown={(event) => {
                if (event.ctrlKey || event.metaKey || event.altKey || !view.ready) return;
                const volume = sliderValueAtKey(event.key, state.volume, 0, 130, 5);
                if (volume === null) return;
                event.preventDefault();
                event.stopPropagation();
                void setVolume(volume);
              }}
              onClick={(e) => {
                if (!view.ready) return;
                const volume = volumeAtClick(e);
                if (volume !== null) void setVolume(volume);
              }}
            >
              <div className="volume-fill" style={{ width: `${(state.volume / 130) * 100}%` }} />
            </div>
          </div>

          <button className="tool-btn" onClick={() => setUrlOpen(true)} title={t("menu.open-url")}>
            <svg viewBox="0 0 24 24" aria-hidden="true">
              <path d="M10 13 A5 5 0 0 0 14.2 17.2 L15.5 15.9 A3 3 0 0 1 12.1 12.5 Z" fill="currentColor" stroke="none" />
              <path d="M13.5 10.5 A5 5 0 0 0 9.3 6.3 L8 7.6 A3 3 0 0 1 11.4 11 Z" fill="currentColor" stroke="none" />
              <path d="M14.5 9.5 L18 6 M9.5 14.5 L6 18" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" />
            </svg>
          </button>
          <button
            className="tool-btn"
            onClick={() => setLibraryOpen(true)}
            title={t("library.title")}
            aria-label={t("library.title")}
          >
            <svg viewBox="0 0 24 24" aria-hidden="true">
              <rect x="3" y="3" width="7" height="7" rx="1.4" fill="none" stroke="currentColor" strokeWidth="1.6" />
              <rect x="14" y="3" width="7" height="7" rx="1.4" fill="none" stroke="currentColor" strokeWidth="1.6" />
              <rect x="3" y="14" width="7" height="7" rx="1.4" fill="none" stroke="currentColor" strokeWidth="1.6" />
              <rect x="14" y="14" width="7" height="7" rx="1.4" fill="none" stroke="currentColor" strokeWidth="1.6" />
            </svg>
          </button>
          <button
            className={`tool-btn ${pip ? "active" : ""}`}
            onClick={() => { if (pip) void exitPip(); else void enterPip(); }}
            title={pip ? t("controls.pip-exit") : t("controls.pip")}
            aria-label={pip ? t("controls.pip-exit") : t("controls.pip")}
          >
            {/* Picture-in-picture: a main frame with a smaller frame in the
                corner. Mirrors the native PiP glyph. */}
            <svg viewBox="0 0 24 24" aria-hidden="true">
              <rect x="3" y="4" width="18" height="16" rx="2" fill="none" stroke="currentColor" strokeWidth="1.6" />
              <rect x="11.5" y="11" width="7.5" height="6.5" rx="1.2" fill="none" stroke="currentColor" strokeWidth="1.6" />
            </svg>
          </button>
          <button
            className={`tool-btn ${state.onTop ? "active" : ""}`}
            onClick={toggleOnTop}
            title={t("video.ontop")}
          >
            {/* A window with an arrow pointing INTO it. The old glyph was a box
                with a diagonal arrow leaving the corner, which is the visual
                language for "maximise / pop out" — it was read as fullscreen. */}
            <svg viewBox="0 0 24 24" aria-hidden="true">
              <rect x="3.5" y="5" width="17" height="14" rx="2" fill="none" stroke="currentColor" strokeWidth="1.6" />
              <path d="M12 15.5 V9.2" stroke="currentColor" strokeWidth="1.7" strokeLinecap="round" />
              <path d="M9.1 11.8 L12 8.7 L14.9 11.8" fill="none" stroke="currentColor" strokeWidth="1.7" strokeLinecap="round" strokeLinejoin="round" />
            </svg>
          </button>
          <button
            className={`tool-btn ${sidebarOpen && sidebarTab === "playlist" ? "active" : ""}`}
            onClick={() => toggleSidebar("playlist")}
            title={t("controls.playlist")}
          >
            <svg viewBox="0 0 24 24" aria-hidden="true">
              <path d="M4 6 H20 M4 12 H20 M4 18 H14" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" />
            </svg>
          </button>
          <button
            className={`tool-btn ${sidebarOpen && sidebarTab === "chapters" ? "active" : ""}`}
            onClick={() => toggleSidebar("chapters")}
            disabled={state.chapters.length === 0 && state.idle}
            title={t("panel.chapters")}
          >
            <svg viewBox="0 0 24 24" aria-hidden="true">
              <rect x="3" y="4" width="18" height="16" rx="2" fill="none" stroke="currentColor" strokeWidth="1.6" />
              <path d="M3 9 H21 M8 9 V20 M16 9 V20" stroke="currentColor" strokeWidth="1.6" />
            </svg>
          </button>
          <button
            className="tool-btn about-trigger"
            onClick={() => setAboutOpen(true)}
            aria-label="About Infuse"
            aria-haspopup="dialog"
            title={t("settings.about")}
          >
            <svg viewBox="0 0 24 24" aria-hidden="true" focusable="false">
              <circle cx="12" cy="12" r="9" />
              <line x1="12" y1="10.5" x2="12" y2="16" />
              <circle cx="12" cy="7.5" r="0.7" fill="currentColor" stroke="none" />
            </svg>
          </button>
          <button
            className="tool-btn"
            onClick={() => setSettingsOpen(true)}
            aria-label={t("settings.general")}
            aria-haspopup="dialog"
            title={t("settings.general")}
          >
            <svg viewBox="0 0 24 24" aria-hidden="true" focusable="false">
              <circle cx="12" cy="12" r="3.1" fill="none" stroke="currentColor" strokeWidth="1.6" />
              <path
                d="M12 3.6 L13.7 5.9 L16.5 5.4 L16.9 8.2 L19.4 9.5 L18.2 12 L19.4 14.5 L16.9 15.8 L16.5 18.6 L13.7 18.1 L12 20.4 L10.3 18.1 L7.5 18.6 L7.1 15.8 L4.6 14.5 L5.8 12 L4.6 9.5 L7.1 8.2 L7.5 5.4 L10.3 5.9 Z"
                fill="none"
                stroke="currentColor"
                strokeWidth="1.6"
                strokeLinejoin="round"
              />
            </svg>
          </button>
        </div>
      </div>

      {urlOpen && (
        <div
          className="about-overlay"
          onClick={(event) => {
            if (event.target === event.currentTarget) setUrlOpen(false);
          }}
        >
          <section
            id="url-dialog"
            className="about-dialog url-dialog"
            role="dialog"
            aria-modal="true"
            aria-labelledby="url-dialog-title"
          >
            <div className="about-header">
              <h2 id="url-dialog-title">{t("menu.open-url")}</h2>
              <button
                className="tool-btn about-close"
                onClick={() => setUrlOpen(false)}
                aria-label={t("panel.cancel")}
                title={t("panel.cancel")}
                autoFocus
              >
                <svg viewBox="0 0 24 24" aria-hidden="true">
                  <line x1="6" y1="6" x2="18" y2="18" />
                  <line x1="18" y1="6" x2="6" y2="18" />
                </svg>
              </button>
            </div>
            <form
              className="url-form"
              onSubmit={(event) => {
                event.preventDefault();
                submitUrl();
              }}
            >
              <input
                className="url-input"
                type="text"
                value={urlInput}
                onChange={(event) => setUrlInput(event.target.value)}
                placeholder={t("panel.url.hint")}
                autoFocus
                spellCheck={false}
              />
              <button className="url-submit" type="submit" disabled={urlInput.trim() === ""}>
                {t("panel.url.open")}
              </button>
            </form>
          </section>
        </div>
      )}

      {settingsOpen && <SettingsPanel onClose={closeSettings} />}

      {aboutOpen && (
        <div
          className="about-overlay"
          onClick={(event) => {
            if (event.target === event.currentTarget) closeAbout();
          }}
        >
          <section
            id="about-dialog"
            className="about-dialog"
            role="dialog"
            aria-modal="true"
            aria-labelledby="about-dialog-title"
            aria-describedby="about-dialog-description"
          >
            <div className="about-header">
              <div>
                <h2 id="about-dialog-title">Infuse</h2>
                <p className="about-version">
                  Version {versionLoading ? "Loading…" : appVersion ?? "Unavailable"}
                </p>
              </div>
              <button
                ref={aboutCloseRef}
                className="tool-btn about-close"
                onClick={closeAbout}
                aria-label={t("panel.cancel")}
                title={t("panel.cancel")}
              >
                <svg viewBox="0 0 24 24" aria-hidden="true" focusable="false">
                  <line x1="6" y1="6" x2="18" y2="18" />
                  <line x1="18" y1="6" x2="6" y2="18" />
                </svg>
              </button>
            </div>

            <p id="about-dialog-description" className="about-description">Powered by mpv.</p>
            <p className="about-license">
              Licensed under the GNU General Public License, version 3 (GPL v3). You may copy,
              distribute, and modify this software under the terms of that license.
            </p>

            <div className="about-links" aria-label="Project links">
              <button className="about-link" type="button" onClick={() => void openExternal(GITHUB_PROJECT_URL)}>
                GitHub project
                <span aria-hidden="true">↗</span>
              </button>
              <button className="about-link" type="button" onClick={() => void openExternal(GITHUB_RELEASES_URL)}>
                Releases
                <span aria-hidden="true">↗</span>
              </button>
              <button className="about-link" type="button" onClick={() => void openExternal("https://github.com/BrushLLM/brushllm-player/blob/main/LICENSE")}>
                Full license
                <span aria-hidden="true">↗</span>
              </button>
            </div>
          </section>
        </div>
      )}
        </div>
      )}
    </div>
  );
}
