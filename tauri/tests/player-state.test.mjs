import test from "node:test";
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import ts from "../node_modules/typescript/lib/typescript.js";

// Compile the actual dependency-free frontend reducer/geometry with the
// project's existing TypeScript, not a copied implementation or new runner.
const source = await readFile(new URL("../src/player-state.ts", import.meta.url), "utf8");
const compiled = ts.transpileModule(source, { compilerOptions: { target: ts.ScriptTarget.ES2020, module: ts.ModuleKind.ESNext } });
const { applySnapshot, CommandGate, initialView, sameMedia, trackFraction, volumeAtClick, commandError, readableFileName } =
  await import(`data:text/javascript;base64,${Buffer.from(compiled.outputText).toString("base64")}`);
const snapshot = (overrides = {}) => ({
  generation: 1, mediaEpoch: 1, revision: 12, connected: true, ready: true, error: null, endFile: null,
  properties: {
    pause: false, "time-pos": 3.5, duration: 10, "idle-active": false,
    "media-title": "Synthetic media", filename: "test.wav", path: "/media/test.wav", volume: 65, mute: false,
    speed: 1.25, "playlist-count": 2, "playlist-pos": 1,
    playlist: [
      { filename: "/media/a.mkv", title: "Intro", current: false, playing: false },
      { filename: "/media/b.mkv", current: true, playing: true },
    ],
    "chapter-list": [
      { title: "Cold open", time: 0 },
      { title: "", time: 42.5 },
    ],
    chapter: 1,
    "track-list": [
      { id: 1, type: "video", title: "Main", lang: "und", selected: true },
      { id: 1, type: "audio", title: "Commentary", lang: "en", selected: false },
      { id: 2, type: "audio", lang: "ja", selected: true },
      { id: 3, type: "sub", lang: "zh", selected: true },
      { id: 9, type: "secondSub", selected: false },
    ],
    aid: 2, sid: 3,
    "ab-loop-a": 10, "ab-loop-b": 20,
    "loop-file": "inf", "loop-playlist": "no",
    "sub-delay": 0.15, "audio-delay": -0.05,
    hwdec: "auto-safe", deinterlace: true,
    brightness: 10, contrast: -5, saturation: 100,
    ontop: true,
    "video-aspect-override": "16:9", "video-rotate": 90,
  }, ...overrides,
});

test("delayed startup or refresh recovers all properties from snapshot", () => {
  const next = applySnapshot(initialView, snapshot());
  assert.deepEqual(next.player, {
    paused: false, position: 3.5, duration: 10, idle: false,
    mediaTitle: "Synthetic media", fileName: "test.wav", mediaPath: "/media/test.wav", volume: 65, muted: false,
    speed: 1.25, playlistCount: 2, playlistPos: 1,
    playlist: [
      { filename: "/media/a.mkv", title: "Intro", current: false, playing: false },
      { filename: "/media/b.mkv", title: null, current: true, playing: true },
    ],
    chapters: [
      { title: "Cold open", time: 0 },
      { title: "Chapter 1", time: 42.5 },
    ],
    currentChapter: 1,
    tracks: [
      { id: 1, type: "video", title: "Main", lang: "und", selected: true },
      { id: 1, type: "audio", title: "Commentary", lang: "en", selected: false },
      { id: 2, type: "audio", title: null, lang: "ja", selected: true },
      { id: 3, type: "sub", title: null, lang: "zh", selected: true },
    ],
    audioTrackId: 2, subtitleTrackId: 3,
    abLoopA: 10, abLoopB: 20,
    loopFile: true, loopPlaylist: false,
    subDelay: 0.15, audioDelay: -0.05,
    hwdec: "auto-safe", deinterlace: true,
    brightness: 10, contrast: -5, saturation: 100,
    onTop: true,
    aspectMode: "16:9", rotation: 90,
  });
  assert.equal(next.ready, true);
});

test("events before invoke snapshot and out-of-order events never rewind state", () => {
  const event = applySnapshot(initialView, snapshot({ revision: 20 }));
  assert.equal(applySnapshot(event, snapshot({ revision: 12 })), event);
  assert.equal(applySnapshot(event, snapshot({ revision: 20 })), event);
  assert.equal(applySnapshot(event, snapshot({ revision: 21 })).revision, 21);
});

test("reconnect accepts a lower revision but rejects every old generation", () => {
  const old = applySnapshot(initialView, snapshot({ revision: 100 }));
  const reconnected = applySnapshot(old, snapshot({ generation: 2, revision: 1, ready: false, properties: {} }));
  assert.equal(reconnected.player.duration, 0);
  assert.equal(reconnected.player.playlistCount, 0);
  assert.equal(reconnected.player.idle, true);
  assert.equal(applySnapshot(reconnected, snapshot({ generation: 1, revision: 999 })), reconnected);
});

test("EOF clears old playback state and string load errors remain visible while idle", () => {
  const playing = applySnapshot(initialView, snapshot());
  const next = applySnapshot(playing, snapshot({
    revision: 13, connected: false, ready: false,
    endFile: { reason: "error", file_error: "loading failed" },
  }));
  assert.equal(next.player.idle, true);
  assert.equal(next.player.duration, 0);
  assert.equal(next.ready, false);
  assert.equal(next.error, "loading failed");
});

test("normal EOF, stop and quit are not playback errors; later successful load recovers", () => {
  for (const reason of ["eof", "stop", "quit"]) {
    const next = applySnapshot(initialView, snapshot({ endFile: { reason, file_error: null } }));
    assert.equal(next.error, null);
  }
  const failed = applySnapshot(initialView, snapshot({ error: "loading failed" }));
  assert.equal(applySnapshot(failed, snapshot({ revision: 13 })).error, null);
});

test("unavailable properties reset to safe defaults without NaN", () => {
  const next = applySnapshot(initialView, snapshot({ properties: {
    pause: null, duration: null, "time-pos": "NaN", speed: Number.NaN,
    volume: Number.POSITIVE_INFINITY, "playlist-pos": null,
  } }));
  assert.equal(next.player.paused, true);
  assert.equal(next.player.duration, 0);
  assert.equal(next.player.position, 0);
  assert.equal(next.player.speed, 1);
  assert.equal(next.player.volume, 100);
  assert.equal(next.player.playlistPos, -1);
});

test("mpv no/inf strings map to null and false for optional ids and loops", () => {
  const next = applySnapshot(initialView, snapshot({ properties: {
    "ab-loop-a": "no", "ab-loop-b": null,
    aid: "no", sid: "no", chapter: "no",
    "loop-file": "inf", "loop-playlist": "no",
    hwdec: "no", "sub-delay": 0, "audio-delay": 0,
  } }));
  assert.equal(next.player.abLoopA, null);
  assert.equal(next.player.abLoopB, null);
  assert.equal(next.player.audioTrackId, null);
  assert.equal(next.player.subtitleTrackId, null);
  assert.equal(next.player.currentChapter, null);
  assert.equal(next.player.loopFile, true);
  assert.equal(next.player.loopPlaylist, false);
  assert.equal(next.player.hwdec, "no");
  assert.equal(next.player.subDelay, 0);
  assert.equal(next.player.audioDelay, 0);
});

test("disconnection falls back to safe defaults for every new field", () => {
  const playing = applySnapshot(initialView, snapshot());
  const next = applySnapshot(playing, snapshot({
    revision: 13, connected: false, ready: false, endFile: null,
  }));
  assert.deepEqual(next.player.playlist, []);
  assert.deepEqual(next.player.chapters, []);
  assert.deepEqual(next.player.tracks, []);
  assert.equal(next.player.currentChapter, null);
  assert.equal(next.player.audioTrackId, null);
  assert.equal(next.player.subtitleTrackId, null);
  assert.equal(next.player.abLoopA, null);
  assert.equal(next.player.abLoopB, null);
  assert.equal(next.player.loopFile, false);
  assert.equal(next.player.loopPlaylist, false);
  assert.equal(next.player.subDelay, 0);
  assert.equal(next.player.audioDelay, 0);
  assert.equal(next.player.hwdec, "no");
  assert.equal(next.player.deinterlace, false);
  assert.equal(next.player.brightness, 0);
  assert.equal(next.player.contrast, 0);
  assert.equal(next.player.saturation, 0);
  assert.equal(next.player.onTop, false);
});

test("start-file clears media-scoped fields while global settings survive", () => {
  // The backend nulls media-scoped properties on start-file (a new mediaEpoch)
  // but keeps global settings like brightness, hwdec, loop-file and ontop.
  const mediaA = applySnapshot(initialView, snapshot());
  const mediaB = applySnapshot(mediaA, snapshot({
    revision: 13, mediaEpoch: 2, properties: {
      pause: true, "time-pos": 0, duration: 0, "idle-active": true,
      "media-title": "", filename: "", volume: 65, mute: false, speed: 1.25,
      "playlist-count": 1, "playlist-pos": 0,
      playlist: [{ filename: "/media/next.mkv", current: true, playing: true }],
      "chapter-list": null, chapter: null, "track-list": null,
      aid: null, sid: null, "ab-loop-a": null, "ab-loop-b": null,
      "sub-delay": null, "audio-delay": null,
      "loop-file": "inf", "loop-playlist": "no",
      hwdec: "auto-safe", deinterlace: true,
      brightness: 10, contrast: -5, saturation: 100, ontop: true,
    },
  }));
  assert.equal(sameMedia(mediaA, mediaB), false);
  assert.deepEqual(mediaB.player.chapters, []);
  assert.deepEqual(mediaB.player.tracks, []);
  assert.equal(mediaB.player.currentChapter, null);
  assert.equal(mediaB.player.audioTrackId, null);
  assert.equal(mediaB.player.subtitleTrackId, null);
  assert.equal(mediaB.player.abLoopA, null);
  assert.equal(mediaB.player.abLoopB, null);
  assert.equal(mediaB.player.subDelay, 0);
  assert.equal(mediaB.player.audioDelay, 0);
  assert.deepEqual(mediaB.player.playlist,
    [{ filename: "/media/next.mkv", title: null, current: true, playing: true }]);
  // Global settings survive the file change.
  assert.equal(mediaB.player.loopFile, true);
  assert.equal(mediaB.player.hwdec, "auto-safe");
  assert.equal(mediaB.player.deinterlace, true);
  assert.equal(mediaB.player.brightness, 10);
  assert.equal(mediaB.player.contrast, -5);
  assert.equal(mediaB.player.saturation, 100);
  assert.equal(mediaB.player.onTop, true);
});

test("playlist names decode URLs without leaking credentials", () => {
  const url = "http://user:secret@192.168.1.10:5244/dav/TV/%E7%BB%9D%E5%91%BD%E6%AF%92%E5%B8%88.S01E03.mkv";
  const name = readableFileName(url);
  assert.equal(name, "绝命毒师.S01E03.mkv");
  assert.equal(name.includes("secret"), false);
  assert.equal(name.includes("192.168.1.10"), false);
  assert.equal(readableFileName("/media/Show.S01E02.mkv"), "Show.S01E02.mkv");
  assert.equal(readableFileName("plain.mkv"), "plain.mkv");
  assert.equal(readableFileName(""), "");
});

test("volume uses currentTarget for fill and background at 0/65/100/130", () => {
  const fullTrack = { getBoundingClientRect: () => ({ left: 20, width: 62 }) };
  for (const volume of [0, 65, 100, 130]) {
    for (const target of [fullTrack, { getBoundingClientRect: () => ({ left: 20, width: 62 * volume / 130 }) }]) {
      assert.equal(volumeAtClick({ clientX: 51, currentTarget: fullTrack, target }), 65);
    }
  }
});

test("volume clamps outside clicks and ignores zero/non-finite widths", () => {
  const event = (clientX, width = 62) => ({ clientX, currentTarget: { getBoundingClientRect: () => ({ left: 20, width }) } });
  assert.equal(volumeAtClick(event(-10)), 0);
  assert.equal(volumeAtClick(event(200)), 130);
  assert.equal(volumeAtClick(event(30, 0)), null);
  assert.equal(volumeAtClick(event(30, Number.NaN)), null);
  assert.equal(trackFraction(Number.NaN, 0, 1), null);
});

test("same-connection start-file invalidates a drag captured for the previous media", () => {
  const mediaA = applySnapshot(initialView, snapshot());
  const drag = { generation: mediaA.generation, mediaEpoch: mediaA.mediaEpoch };
  assert.equal(sameMedia(drag, mediaA), true);
  const mediaB = applySnapshot(mediaA, snapshot({ revision: 13, mediaEpoch: 2, properties: { duration: 100 } }));
  assert.equal(mediaB.generation, mediaA.generation);
  assert.equal(sameMedia(drag, mediaB), false);
  const seeks = [];
  if (sameMedia(drag, mediaB)) seeks.push(mediaA.player.duration / 2);
  assert.deepEqual(seeks, []);
});

test("late failure A cannot overwrite later successful command B on the same connection", async () => {
  const gate = new CommandGate();
  let error = null;
  let rejectA;
  const pendingA = new Promise((_, reject) => { rejectA = reject; });
  const requestA = gate.begin();
  const completionA = pendingA.catch((failure) => {
    if (gate.accepts(requestA)) error = failure;
  });
  const requestB = gate.begin();
  await Promise.resolve("success B");
  if (gate.accepts(requestB)) error = null;
  rejectA("late failure A");
  await completionA;
  assert.equal(error, null);
  assert.equal(gate.accepts(requestA), false);
  assert.equal(gate.accepts(requestB), true);
});

test("new media clears an old command error and invalidates pending failures", () => {
  const gate = new CommandGate();
  const request = gate.begin();
  let error = "command A failed";
  const mediaA = applySnapshot(initialView, snapshot());
  const mediaB = applySnapshot(mediaA, snapshot({ revision: 13, mediaEpoch: 2 }));
  if (!sameMedia(mediaA, mediaB)) { gate.invalidate(); error = null; }
  if (gate.accepts(request)) error = "late A failure";
  assert.equal(error, null);
  assert.equal(gate.accepts(request), false);
});

test("invoke rejections retain backend generation and actionable message", () => {
  assert.deepEqual(commandError({ generation: 3, message: "mpv command failed: property not found" }),
    { generation: 3, message: "mpv command failed: property not found" });
  assert.deepEqual(commandError("IPC disconnected"), { message: "IPC disconnected" });
  assert.equal(commandError(new Error("Timeout")).message, "Timeout");
});

// The project intentionally has no DOM test runner. Keep this contract check
// dependency-free while ensuring the user-facing About surface stays complete.
test("About surface exposes version, license, links, and accessible close paths", async () => {
  const appSource = await readFile(new URL("../src/App.tsx", import.meta.url), "utf8");
  const styles = await readFile(new URL("../src/index.css", import.meta.url), "utf8");
  const packageJson = JSON.parse(await readFile(new URL("../package.json", import.meta.url), "utf8"));

  assert.match(appSource, /getVersion/);
  assert.match(appSource, /Version \{versionLoading \? "Loading…" : appVersion \?\? "Unavailable"\}/);
  assert.doesNotMatch(appSource, new RegExp(`Version ${packageJson.version.replace(/[.*+?^${}()|[\\]\\\\]/g, "\\\\$&")}`));
  assert.match(appSource, /aria-label="About BrushLLM Player"/);
  assert.match(appSource, /role="dialog"/);
  assert.match(appSource, /aria-modal="true"/);
  assert.match(appSource, /event\.key === "Escape"/);
  assert.match(appSource, /Powered by mpv/);
  assert.match(appSource, /GPL v3/);
  assert.ok(appSource.includes("https://github.com/BrushLLM/brushllm-player"));
  assert.ok(appSource.includes("https://github.com/BrushLLM/brushllm-player/releases"));
  assert.match(appSource, /openUrl as openExternal/);
  assert.doesNotMatch(appSource, /window\.open\(GITHUB/);
  assert.match(appSource, /Full license/);
  assert.match(appSource, /event\.key === "Tab"/);
  assert.match(styles, /\.about-overlay/);
  assert.match(styles, /\.about-dialog/);
  assert.match(styles, /\.about-trigger/);
});

// --- Agent F: library (history/bookmarks) pure functions ---

// Compile library-state.ts the same way the player-state functions above are
// compiled: with the project's own TypeScript, as an importable module.
const librarySource = await readFile(new URL("../src/library-state.ts", import.meta.url), "utf8");
const libraryCompiled = ts.transpileModule(librarySource, {
  compilerOptions: { target: ts.ScriptTarget.ES2020, module: ts.ModuleKind.ESNext },
});
const { formatRelativeTime, formatHistorySubtitle, formatBookmarkTime, historyProgress, isCompleted, resumePosition } =
  await import(`data:text/javascript;base64,${Buffer.from(libraryCompiled.outputText).toString("base64")}`);

test("formatRelativeTime buckets elapsed time like the mac relative formatter", () => {
  const now = 1_700_000_000;
  assert.equal(formatRelativeTime(now, now), "just now");
  assert.equal(formatRelativeTime(now - 30, now), "just now");
  assert.equal(formatRelativeTime(now - 59, now), "just now");
  assert.equal(formatRelativeTime(now - 60, now), "1m ago");
  assert.equal(formatRelativeTime(now - 5 * 60, now), "5m ago");
  assert.equal(formatRelativeTime(now - 59 * 60, now), "59m ago");
  assert.equal(formatRelativeTime(now - 60 * 60, now), "1h ago");
  assert.equal(formatRelativeTime(now - 3 * 3600, now), "3h ago");
  assert.equal(formatRelativeTime(now - 23 * 3600, now), "23h ago");
  assert.equal(formatRelativeTime(now - 24 * 3600, now), "1d ago");
  assert.equal(formatRelativeTime(now - 2 * 86400, now), "2d ago");
  assert.equal(formatRelativeTime(now - 6 * 86400, now), "6d ago");
});

test("formatRelativeTime falls back to YYYY-MM-DD after a week and across years", () => {
  const now = 1_700_000_000;
  assert.equal(formatRelativeTime(now - 7 * 86400, now), formatRelativeTime(now - 7 * 86400, now));
  assert.match(formatRelativeTime(now - 7 * 86400, now), /^\d{4}-\d{2}-\d{2}$/);
  // Fixed local-time anchors: 2023-11-14 and 1999-12-31 (no DST transition
  // crosses midnight for these dates in any common timezone).
  const local = (s) => {
    const [y, m, d] = s.split("-").map(Number);
    return Math.floor(new Date(y, m - 1, d, 12, 0, 0).getTime() / 1000);
  };
  assert.equal(formatRelativeTime(local("2023-11-14"), local("2023-11-14")), "just now");
  assert.equal(formatRelativeTime(local("1999-12-31"), local("2023-11-14")), "1999-12-31");
  // Reversed clock skew: a "future" timestamp never formats as a negative or
  // future date, it reads as "just now" (asserted again below for NaN safety).
  assert.equal(formatRelativeTime(local("2023-11-14"), local("1999-12-31")), "just now");
});

test("formatRelativeTime tolerates zero, future timestamps and non-finite input", () => {
  const now = 1_700_000_000;
  assert.equal(formatRelativeTime(0, 0), "just now");
  // Clock skew: a future lastPlayedAt reads as "just now", never negative.
  assert.equal(formatRelativeTime(now + 5000, now), "just now");
  assert.equal(formatRelativeTime(now + 5000, now + 5000), "just now");
  assert.equal(formatRelativeTime(Number.NaN, now), "");
  assert.equal(formatRelativeTime(now, Number.NaN), "");
  assert.equal(formatRelativeTime(Number.POSITIVE_INFINITY, now), "");
});

test("formatHistorySubtitle renders position/duration and the relative time", () => {
  const now = 1_700_000_000;
  const entry = {
    path: "/media/a.mkv", title: "Movie", duration: 5025, position: 754,
    lastPlayedAt: now - 5 * 60, playCount: 3,
  };
  assert.equal(formatHistorySubtitle(entry, now), "12:34 / 1:23:45 · 5m ago");
  // Unknown duration keeps the subtitle readable instead of "0:00".
  assert.equal(
    formatHistorySubtitle({ ...entry, duration: 0, position: 0, lastPlayedAt: now }, now),
    "0:00 / --:-- · just now",
  );
  assert.equal(
    formatHistorySubtitle({ ...entry, position: Number.NaN, lastPlayedAt: now - 3 * 3600 }, now),
    "0:00 / 1:23:45 · 3h ago",
  );
});

test("formatBookmarkTime uses the shared mm:ss / h:mm:ss clock format", () => {
  assert.equal(formatBookmarkTime(0), "0:00");
  assert.equal(formatBookmarkTime(5.9), "0:05");
  assert.equal(formatBookmarkTime(65), "1:05");
  assert.equal(formatBookmarkTime(754), "12:34");
  assert.equal(formatBookmarkTime(3600), "1:00:00");
  assert.equal(formatBookmarkTime(5025), "1:23:45");
  assert.equal(formatBookmarkTime(-10), "0:00");
  assert.equal(formatBookmarkTime(Number.NaN), "0:00");
});

// --- Phase 3: i18n system-language resolution (resolveSystemLanguage) ---

// i18n.ts imports React (useSyncExternalStore) and the JSON tables. The test
// compiles it with the project's TypeScript, then rewrites the two kinds of
// static import: React's hooks become stubs (unused by resolveSystemLanguage)
// and the JSON imports read from an injected __TABLES__ object, making the
// module fully self-contained.
const i18nSource = await readFile(new URL("../src/i18n.ts", import.meta.url), "utf8");
const i18nCompiled = ts.transpileModule(i18nSource, {
  compilerOptions: { target: ts.ScriptTarget.ES2020, module: ts.ModuleKind.ESNext },
}).outputText;
const languageTables = {};
for (const code of ["en", "de", "es", "fr", "pt-BR", "ja", "zh-Hans", "zh-Hant", "ko"]) {
  languageTables[code] = JSON.parse(await readFile(new URL(`../src/i18n/${code}.json`, import.meta.url), "utf8"));
}
const dataUrl = (text) => `data:text/javascript;base64,${Buffer.from(text).toString("base64")}`;
const i18nModuleSource = i18nCompiled
  .replace(/import React, { useCallback, useSyncExternalStore } from "react";?/, "const useCallback = () => {}, useSyncExternalStore = () => {};")
  .replace(/import { useCallback, useSyncExternalStore } from "react";?/, "const useCallback = () => {}, useSyncExternalStore = () => {};")
  .replace(/import (\w+) from "\.\/i18n\/(\w[\w-]*)\.json";?/g, 'const $1 = __TABLES__["$2"];');
const i18nFactorySource = `const __TABLES__ = ${JSON.stringify(languageTables)};\n${i18nModuleSource}`;
const { resolveSystemLanguage, t: translate, LANGUAGES: languageList } = await import(dataUrl(i18nFactorySource));

test("resolveSystemLanguage maps browser preference lists like the mac systemLanguageCode", () => {
  // Exact regional match.
  assert.equal(resolveSystemLanguage(["en-US", "en"]), "en");
  assert.equal(resolveSystemLanguage(["pt-BR", "en-US"]), "pt-BR");
  assert.equal(resolveSystemLanguage(["de-DE", "en-US"]), "de");
  assert.equal(resolveSystemLanguage(["fr-FR"]), "fr");
  assert.equal(resolveSystemLanguage(["ja-JP"]), "ja");
  assert.equal(resolveSystemLanguage(["ko-KR"]), "ko");
  // Chinese script detection: script subtag and TW/HK/MO regions -> Hant.
  assert.equal(resolveSystemLanguage(["zh-Hans-CN", "en-US"]), "zh-Hans");
  assert.equal(resolveSystemLanguage(["zh-Hant-TW"]), "zh-Hant");
  assert.equal(resolveSystemLanguage(["zh-TW"]), "zh-Hant");
  assert.equal(resolveSystemLanguage(["zh-HK"]), "zh-Hant");
  assert.equal(resolveSystemLanguage(["zh-MO"]), "zh-Hant");
  assert.equal(resolveSystemLanguage(["zh"]), "zh-Hans");
  assert.equal(resolveSystemLanguage(["zh-CN"]), "zh-Hans");
  // Base language match ("en-US" -> "en") and regional fallback
  // ("pt-PT" has no "pt" table, so the pt-BR prefix candidate wins).
  assert.equal(resolveSystemLanguage(["pt-PT", "en-US"]), "pt-BR");
  assert.equal(resolveSystemLanguage(["pt"]), "pt-BR");
  // No match at all falls back to English.
  assert.equal(resolveSystemLanguage(["xx-XX", "yy"]), "en");
  assert.equal(resolveSystemLanguage([]), "en");
  // The first preferred language wins over later entries.
  assert.equal(resolveSystemLanguage(["es-ES", "de-DE", "en-US"]), "es");
});

test("t() translates per language and falls back to English then the key", () => {
  assert.equal(translate("panel.playlist.empty", "en"), "Playlist is empty");
  assert.equal(translate("panel.playlist.empty", "zh-Hans"), "播放列表为空");
  assert.equal(translate("settings.language.system", "ja"), "システムの言語");
  // "system" resolves through the browser preference list.
  assert.equal(translate("panel.playlist.empty", "system"), "Playlist is empty");
  // Missing keys fall back to English, then to the key name itself.
  assert.equal(translate("nonexistent.key", "zh-Hans"), "nonexistent.key");
  assert.equal(translate("nonexistent.key", "en"), "nonexistent.key");
});

test("language list ships the ten mac entries with endonym labels", () => {
  assert.deepEqual(languageList.map(({ code }) => code), [
    "system", "en", "de", "es", "fr", "pt-BR", "ja", "zh-Hans", "zh-Hant", "ko",
  ]);
  const labels = Object.fromEntries(languageList.map(({ code, label }) => [code, label]));
  assert.equal(labels.en, "English");
  assert.equal(labels.de, "Deutsch");
  assert.equal(labels.es, "Español");
  assert.equal(labels.fr, "Français");
  assert.equal(labels["pt-BR"], "Português (Brasil)");
  assert.equal(labels.ja, "日本語");
  assert.equal(labels["zh-Hans"], "简体中文");
  assert.equal(labels["zh-Hant"], "繁體中文");
  assert.equal(labels.ko, "한국어");
  // The "system" entry's label is resolved through t() at render time; the
  // static fallback is the English string.
  assert.equal(labels.system, translate("settings.language.system", "en"));
});

// --- Phase 4: media-server pure functions (server-state.ts) ---

// Compiled the same way as the player-state and library-state modules above.
const serverSource = await readFile(new URL("../src/server-state.ts", import.meta.url), "utf8");
const serverCompiled = ts.transpileModule(serverSource, {
  compilerOptions: { target: ts.ScriptTarget.ES2020, module: ts.ModuleKind.ESNext },
});
const {
  isPlayable, nameExtension, parseModifiedAt, sortMediaItems, compareMediaItems,
  composeBaseUrl, requiredFieldsFilled, serverDisplayName, formFieldsFromSource,
  hostLabel, formatItemSize, naturalCompare, isVideoFile, isSubtitleFile, coverCandidateFor,
  parseEpisodeNumber, groupSeries, groupSeriesList, episodeLabel, seasonFolderNumber,
  splitSeasonFolder, showTitleFromFileName,
} = await import(`data:text/javascript;base64,${Buffer.from(serverCompiled.outputText).toString("base64")}`);

/** MediaItem factory for compact fixtures. */
const item = (overrides = {}) => ({
  id: overrides.name ?? `id-${Math.random().toString(36).slice(2)}`,
  name: "file",
  isDirectory: false,
  size: 0,
  modifiedAt: null,
  mediaType: null,
  ...overrides,
});

test("isPlayable follows the mac MediaItem rule per kind", () => {
  // Directories never play, for any kind.
  assert.equal(isPlayable(item({ name: "Movies", isDirectory: true }), "webdav"), false);
  assert.equal(isPlayable(item({ name: "Library", isDirectory: true, mediaType: "video" }), "emby"), false);
  // Filesystem kinds use the extension whitelist (case-insensitive).
  for (const kind of ["webdav", "smb", "ftp"]) {
    assert.equal(isPlayable(item({ name: "movie.MKV" }), kind), true);
    assert.equal(isPlayable(item({ name: "track.flac" }), kind), true);
    assert.equal(isPlayable(item({ name: "stream.m3u8" }), kind), true);
    assert.equal(isPlayable(item({ name: "notes.txt" }), kind), false);
    assert.equal(isPlayable(item({ name: "archive.tar.gz" }), kind), false);
    assert.equal(isPlayable(item({ name: "noextension" }), kind), false);
  }
  // Emby/Jellyfin ignore extensions and require a media type.
  for (const kind of ["emby", "jellyfin"]) {
    assert.equal(isPlayable(item({ name: "anything", mediaType: "video" }), kind), true);
    assert.equal(isPlayable(item({ name: "anything", mediaType: "audio" }), kind), true);
    assert.equal(isPlayable(item({ name: "movie.mkv", mediaType: null }), kind), false);
  }
});

test("nameExtension mirrors NSString.pathExtension edge cases", () => {
  assert.equal(nameExtension("movie.MKV"), "mkv");
  assert.equal(nameExtension("a.b.c.mp4"), "mp4");
  assert.equal(nameExtension(".hidden"), "");
  assert.equal(nameExtension("noextension"), "");
  assert.equal(nameExtension("trailing."), "");
  assert.equal(nameExtension("dir/file.mkv"), "mkv");
  assert.equal(nameExtension("dir.d/file"), "");
});

test("parseModifiedAt reads unix-seconds strings, ISO8601 and rejects garbage", () => {
  assert.equal(parseModifiedAt("1700000000"), 1700000000);
  assert.equal(parseModifiedAt(" 1699999999 "), 1699999999);
  assert.equal(parseModifiedAt("-100"), -100);
  // ISO8601 (Emby DateModified) parses to unix seconds.
  assert.equal(parseModifiedAt("1970-01-01T00:00:30Z"), 30);
  assert.equal(parseModifiedAt("2023-11-14T22:13:20Z"), 1700000000);
  // Unknown forms read as null, never NaN.
  assert.equal(parseModifiedAt(null), null);
  assert.equal(parseModifiedAt(""), null);
  assert.equal(parseModifiedAt("   "), null);
  assert.equal(parseModifiedAt("not a date"), null);
  assert.equal(parseModifiedAt("NaN"), null);
  assert.equal(parseModifiedAt("Infinity"), null);
});

test("name sort keeps folders on top in both directions, names case-insensitive", () => {
  const files = [item({ name: "banana.mkv" }), item({ name: "Apple.mkv" }), item({ name: "cherry.mkv" })];
  const folders = [item({ name: "zeta", isDirectory: true }), item({ name: "Alpha", isDirectory: true })];
  const all = [...files, ...folders];

  const ascending = sortMediaItems(all, "name", true).map((entry) => entry.name);
  assert.deepEqual(ascending, ["Alpha", "zeta", "Apple.mkv", "banana.mkv", "cherry.mkv"]);

  // Descending flips names but folders stay on top (mac rule).
  const descending = sortMediaItems(all, "name", false).map((entry) => entry.name);
  assert.deepEqual(descending, ["zeta", "Alpha", "cherry.mkv", "banana.mkv", "Apple.mkv"]);
});

test("modified sort mixes folders and files by date; unknown dates always last", () => {
  const entries = [
    item({ name: "old-file", modifiedAt: "100" }),
    item({ name: "new-folder", isDirectory: true, modifiedAt: "300" }),
    item({ name: "mid-file", modifiedAt: "200" }),
    item({ name: "unknown-file", modifiedAt: null }),
    item({ name: "unknown-folder", isDirectory: true, modifiedAt: null }),
  ];
  const ascending = sortMediaItems(entries, "modified", true).map((entry) => entry.name);
  assert.deepEqual(ascending, ["old-file", "mid-file", "new-folder", "unknown-file", "unknown-folder"]);
  // Descending flips known dates; unknown entries still trail.
  const descending = sortMediaItems(entries, "modified", false).map((entry) => entry.name);
  assert.deepEqual(descending, ["new-folder", "mid-file", "old-file", "unknown-file", "unknown-folder"]);
  // A known/unknown pair never falls back to a name comparison: "aaa" with a
  // date orders before "zzz" without one in both directions.
  const pair = [item({ name: "zzz", modifiedAt: null }), item({ name: "aaa", modifiedAt: "5" })];
  assert.deepEqual(sortMediaItems(pair, "modified", true).map((e) => e.name), ["aaa", "zzz"]);
  assert.deepEqual(sortMediaItems(pair, "modified", false).map((e) => e.name), ["aaa", "zzz"]);
});

test("modified sort falls back to ascending name when dates tie", () => {
  const entries = [
    item({ name: "b.mkv", modifiedAt: "100" }),
    item({ name: "a.mkv", modifiedAt: "100" }),
  ];
  assert.deepEqual(sortMediaItems(entries, "modified", true).map((e) => e.name), ["a.mkv", "b.mkv"]);
  // The fallback stays ascending even in descending mode (mac behavior).
  assert.deepEqual(sortMediaItems(entries, "modified", false).map((e) => e.name), ["a.mkv", "b.mkv"]);
});

test("size sort sinks folders to the bottom in both directions", () => {
  const entries = [
    item({ name: "big.mkv", size: 900 }),
    item({ name: "small.mkv", size: 100 }),
    item({ name: "folder-new", isDirectory: true, size: 0, modifiedAt: "300" }),
    item({ name: "folder-old", isDirectory: true, size: 0, modifiedAt: "100" }),
  ];
  const ascending = sortMediaItems(entries, "size", true).map((entry) => entry.name);
  assert.deepEqual(ascending, ["small.mkv", "big.mkv", "folder-old", "folder-new"]);
  // Descending: biggest file first, folders still last (newest first among
  // themselves — folders compare by date, not size).
  const descending = sortMediaItems(entries, "size", false).map((entry) => entry.name);
  assert.deepEqual(descending, ["big.mkv", "small.mkv", "folder-new", "folder-old"]);
});

test("size sort ties fall back to the ascending name", () => {
  const entries = [
    item({ name: "b.mkv", size: 500 }),
    item({ name: "a.mkv", size: 500 }),
  ];
  assert.deepEqual(sortMediaItems(entries, "size", true).map((e) => e.name), ["a.mkv", "b.mkv"]);
  assert.deepEqual(sortMediaItems(entries, "size", false).map((e) => e.name), ["a.mkv", "b.mkv"]);
});

test("natural name sort puts episode 2 before episode 10", () => {
  assert.ok(naturalCompare("第2集.mkv", "第10集.mkv") < 0);
  assert.ok(naturalCompare("Show.S01E02.mkv", "Show.S01E10.mkv") < 0);
  assert.ok(naturalCompare("E2", "E10") < 0);
  assert.ok(naturalCompare("E02", "E2") !== 0 || naturalCompare("E2", "E02") !== 0);
  const entries = [
    item({ name: "第10集.mkv" }), item({ name: "第2集.mkv" }),
    item({ name: "第1集.mkv" }), item({ name: "第20集.mkv" }),
  ];
  assert.deepEqual(sortMediaItems(entries, "name", true).map((entry) => entry.name), [
    "第1集.mkv", "第2集.mkv", "第10集.mkv", "第20集.mkv",
  ]);
});

test("video and subtitle filters keep the library focused", () => {
  assert.equal(isVideoFile("Movie.2160p.mkv"), true);
  assert.equal(isVideoFile("Movie.iso"), true);
  assert.equal(isVideoFile("song.flac"), false);
  assert.equal(isVideoFile("cover.jpg"), false);
  assert.equal(isSubtitleFile("Movie.zh-Hans.ass"), true);
  assert.equal(isSubtitleFile("Movie.srt"), true);
  assert.equal(isSubtitleFile("Movie.mkv"), false);
});

test("a same-stem image is preferred as the cover", () => {
  const siblings = [
    item({ name: "Movie.mkv" }),
    item({ name: "poster.jpg" }),
    item({ name: "Movie.jpg" }),
  ];
  assert.equal(coverCandidateFor("Movie.mkv", siblings)?.name, "Movie.jpg");
  assert.equal(coverCandidateFor("Other.mkv", siblings)?.name, "poster.jpg");
  assert.equal(coverCandidateFor("Other.mkv", [item({ name: "Movie.mkv" })]), null);
});

test("the comparator is total: identical names order by id", () => {
  const left = item({ id: "x1", name: "same.mkv", size: 7, modifiedAt: "50" });
  const right = item({ id: "x2", name: "same.mkv", size: 7, modifiedAt: "50" });
  for (const mode of ["name", "modified", "size"]) {
    for (const ascending of [true, false]) {
      assert.equal(compareMediaItems(left, right, mode, ascending) < 0, true);
      assert.equal(compareMediaItems(right, left, mode, ascending) > 0, true);
      assert.equal(compareMediaItems(left, left, mode, ascending), 0);
    }
  }
});

test("composeBaseUrl assembles each kind like the mac AddServerForm", () => {
  const fields = (overrides = {}) => ({
    kind: "webdav", name: "NAS", scheme: "https", host: "cloud.example.com",
    port: "5006", path: "/dav", username: "user", password: "pass", ...overrides,
  });
  // webdav: scheme + host + port + path.
  assert.equal(composeBaseUrl(fields()), "https://cloud.example.com:5006/dav");
  assert.equal(composeBaseUrl(fields({ scheme: "http", port: "", path: "" })), "http://cloud.example.com");
  // A path without a leading slash gets one.
  assert.equal(composeBaseUrl(fields({ path: "dav" })), "https://cloud.example.com:5006/dav");
  // smb: host + share (the path field is the share name).
  assert.equal(composeBaseUrl(fields({ kind: "smb", path: "media" })), "smb://cloud.example.com/media");
  assert.equal(composeBaseUrl(fields({ kind: "smb", path: "/media" })), "smb://cloud.example.com/media");
  assert.equal(composeBaseUrl(fields({ kind: "smb", port: "", path: "" })), "smb://cloud.example.com");
  // ftp: fixed scheme + optional port + path.
  assert.equal(composeBaseUrl(fields({ kind: "ftp", port: "2121", path: "/video" })), "ftp://cloud.example.com:2121/video");
  assert.equal(composeBaseUrl(fields({ kind: "ftp", port: "", path: "" })), "ftp://cloud.example.com");
  // emby/jellyfin: scheme + host + optional port, no path.
  assert.equal(composeBaseUrl(fields({ kind: "emby", port: "8096", path: "/ignored" })), "https://cloud.example.com:8096");
  assert.equal(composeBaseUrl(fields({ kind: "jellyfin", scheme: "http", port: "" })), "http://cloud.example.com");
  // Whitespace is trimmed.
  assert.equal(composeBaseUrl(fields({ host: "  cloud.example.com  ", port: " 5006 ", path: " /dav " })),
    "https://cloud.example.com:5006/dav");
});

test("requiredFieldsFilled demands a host and, for SMB, a share name", () => {
  const fields = (overrides = {}) => ({
    kind: "webdav", name: "", scheme: "https", host: "", port: "",
    path: "", username: "", password: "", ...overrides,
  });
  assert.equal(requiredFieldsFilled(fields()), false);
  assert.equal(requiredFieldsFilled(fields({ host: "nas.example.com" })), true);
  assert.equal(requiredFieldsFilled(fields({ host: "  " })), false);
  // SMB needs the share too.
  assert.equal(requiredFieldsFilled(fields({ kind: "smb", host: "192.168.1.10" })), false);
  assert.equal(requiredFieldsFilled(fields({ kind: "smb", host: "192.168.1.10", path: "media" })), true);
  // Emby needs nothing beyond the host.
  assert.equal(requiredFieldsFilled(fields({ kind: "emby", host: "media.example.com" })), true);
});

test("serverDisplayName falls back to the host when the title is empty", () => {
  const fields = (overrides = {}) => ({
    kind: "webdav", name: "", scheme: "https", host: "nas.example.com",
    port: "", path: "", username: "", password: "", ...overrides,
  });
  assert.equal(serverDisplayName(fields()), "nas.example.com");
  assert.equal(serverDisplayName(fields({ name: "Living Room NAS" })), "Living Room NAS");
  assert.equal(serverDisplayName(fields({ name: "   " })), "nas.example.com");
});

test("formFieldsFromSource decomposes a saved baseUrl back into form fields", () => {
  const source = (overrides = {}) => ({
    id: "uuid-1", kind: "webdav", name: "NAS", baseUrl: "", username: "user", password: "", ...overrides,
  });
  // webdav round-trip: scheme/host/port/path.
  const webdav = formFieldsFromSource(source({ baseUrl: "https://cloud.example.com:5006/dav" }));
  assert.deepEqual(
    { kind: webdav.kind, scheme: webdav.scheme, host: webdav.host, port: webdav.port, path: webdav.path },
    { kind: "webdav", scheme: "https", host: "cloud.example.com", port: "5006", path: "/dav" },
  );
  // smb: the path field holds the share name without the leading slash.
  const smb = formFieldsFromSource(source({ kind: "smb", baseUrl: "smb://192.168.1.10/media" }));
  assert.deepEqual(
    { kind: smb.kind, host: smb.host, port: smb.port, path: smb.path },
    { kind: "smb", host: "192.168.1.10", port: "", path: "media" },
  );
  // emby: no path, port parsed.
  const emby = formFieldsFromSource(source({ kind: "emby", baseUrl: "http://media.example.com:8096" }));
  assert.deepEqual(
    { kind: emby.kind, scheme: emby.scheme, host: emby.host, port: emby.port, path: emby.path },
    { kind: "emby", scheme: "http", host: "media.example.com", port: "8096", path: "" },
  );
  // Name/username/password prefill.
  assert.equal(formFieldsFromSource(source({ name: "Server", username: "u", password: "p" })).name, "Server");
  // An unparseable URL falls back to the raw string as the host.
  const raw = formFieldsFromSource(source({ baseUrl: "not a url" }));
  assert.equal(raw.host, "not a url");
  // Round-trip: compose(decompose(source)) reproduces the baseUrl.
  const roundTrip = formFieldsFromSource(source({ baseUrl: "https://cloud.example.com:5006/dav" }));
  assert.equal(composeBaseUrl(roundTrip), "https://cloud.example.com:5006/dav");
});

test("hostLabel shows scheme host and port, falling back to the raw URL", () => {
  const source = (baseUrl) => ({ id: "x", kind: "webdav", name: "n", baseUrl, username: "", password: "" });
  assert.equal(hostLabel(source("https://cloud.example.com:5006/dav")), "cloud.example.com:5006");
  assert.equal(hostLabel(source("http://192.168.1.10")), "192.168.1.10");
  assert.equal(hostLabel(source("smb://nas/media")), "nas");
  assert.equal(hostLabel(source("not a url")), "not a url");
});

test("formatItemSize renders binary units and hides zero or invalid sizes", () => {
  assert.equal(formatItemSize(0), "");
  assert.equal(formatItemSize(-5), "");
  assert.equal(formatItemSize(Number.NaN), "");
  assert.equal(formatItemSize(500), "500 B");
  assert.equal(formatItemSize(1024), "1.0 KB");
  assert.equal(formatItemSize(1024 * 1024 * 1.5), "1.5 MB");
  assert.equal(formatItemSize(3 * 1024 ** 3), "3.0 GB");
  assert.equal(formatItemSize(2.5 * 1024 ** 4), "2.5 TB");
});


test("history completion uses the 95 percent rule", () => {
  const entry = (overrides = {}) => ({
    path: "/a", title: "A", duration: 100, position: 50, lastPlayedAt: 1, playCount: 1, ...overrides,
  });
  assert.equal(historyProgress(entry()), 0.5);
  assert.equal(isCompleted(entry({ position: 94.9 })), false);
  assert.equal(isCompleted(entry({ position: 95 })), true);
  assert.equal(resumePosition(entry({ position: 95 })), 0);
  assert.equal(resumePosition(entry({ position: 42 })), 42);
  assert.equal(historyProgress(entry({ duration: 0 })), 0);
});


test("episode names parse into season and episode numbers", () => {
  assert.deepEqual(parseEpisodeNumber("Show.S01E02.mkv"), { season: 1, episode: 2 });
  assert.deepEqual(parseEpisodeNumber("Show 1x10.mkv"), { season: 1, episode: 10 });
  assert.deepEqual(parseEpisodeNumber("剧名 第03集.mkv"), { season: 1, episode: 3 });
  assert.deepEqual(parseEpisodeNumber("剧名 第三集.mkv"), { season: 1, episode: 3 });
  assert.deepEqual(parseEpisodeNumber("剧名 第十二集.mkv"), { season: 1, episode: 12 });
  // A bare number is not an episode outside a season folder.
  assert.equal(parseEpisodeNumber("绝世网红01.mkv"), null);
  assert.equal(parseEpisodeNumber("红色警戒999.mp4"), null);
  assert.deepEqual(parseEpisodeNumber("红色警戒999.mp4", true), { season: 1, episode: 999 });
  assert.deepEqual(parseEpisodeNumber("01.mkv", true), { season: 1, episode: 1 });
  assert.deepEqual(parseEpisodeNumber("Show.S02E10.zh-Hans.srt"), { season: 2, episode: 10 });
  assert.equal(parseEpisodeNumber("Movie.2019.mkv"), null);
  assert.equal(parseEpisodeNumber("Interstellar.mkv"), null);
});

test("season folders carry no show name", () => {
  // "s01" must never be used as a TMDB query: the show lives in the parent.
  for (const name of ["s01", "S1", "Season 2", "season.03", "第3季", "第三季", "1季"]) {
    assert.notEqual(seasonFolderNumber(name), null, name);
  }
  assert.equal(seasonFolderNumber("s01"), 1);
  assert.equal(seasonFolderNumber("Season 2"), 2);
  assert.equal(seasonFolderNumber("第三季"), 3);
  assert.equal(seasonFolderNumber("绝命毒师"), null);
  assert.deepEqual(splitSeasonFolder("绝命毒师 S01"), { title: "绝命毒师", season: 1 });
  assert.deepEqual(splitSeasonFolder("Breaking.Bad.Season.2"), { title: "Breaking.Bad", season: 2 });
  assert.deepEqual(splitSeasonFolder("绝命毒师 第二季"), { title: "绝命毒师", season: 2 });
  assert.equal(splitSeasonFolder("s01"), null);
});

test("bare episode numbers inherit the folder season", () => {
  const items = [item({ name: "01.mkv" }), item({ name: "02.mkv" })];
  const group = groupSeries(items, "绝命毒师", 2);
  assert.ok(group);
  assert.equal(group.title, "绝命毒师");
  assert.deepEqual(group.seasons, [2]);
  // A filename that states its own season always wins over the folder.
  const explicit = groupSeries([item({ name: "Show.S01E01.mkv" }), item({ name: "Show.S01E02.mkv" })], "绝命毒师", 3);
  assert.deepEqual(explicit.seasons, [1]);
});

test("filenames state the show, not the folder", () => {
  assert.equal(showTitleFromFileName("绝命毒师.S01E01.1080p.WEB-DL.mkv"), "绝命毒师");
  assert.equal(showTitleFromFileName("绝世网红03.mkv"), "绝世网红");
  assert.equal(showTitleFromFileName("Show 1x02 [1080p].mkv"), "Show");
  assert.equal(showTitleFromFileName("剧名 第03集.mkv"), "剧名");
  assert.equal(showTitleFromFileName("01.mkv"), "");
  assert.equal(showTitleFromFileName("Breaking.Bad.S02E05.1080p.mkv"), "Breaking Bad");
});

test("one folder can hold several shows with their own posters", () => {
  const items = [
    item({ name: "绝命毒师.S01E01.mkv" }), item({ name: "绝命毒师.S01E02.mkv" }),
    item({ name: "风骚律师.S01E01.mkv" }), item({ name: "风骚律师.S01E02.mkv" }),
  ];
  const groups = groupSeriesList(items, "电视剧");
  assert.equal(groups.length, 2);
  assert.deepEqual(groups.map((group) => group.title).sort(), ["绝命毒师", "风骚律师"].sort());
  for (const group of groups) {
    assert.equal(group.title === "绝命毒师" || group.title === "风骚律师", true);
    assert.equal(group.episodes.length, 2);
  }
  // A single episode of a show stays a plain video row.
  assert.equal(groupSeriesList([item({ name: "绝命毒师.S01E01.mkv" })], "电视剧").length, 0);
});

test("a folder of episodes collapses to one natural-ordered show", () => {
  const items = [
    item({ name: "绝世网红10.mkv" }), item({ name: "绝世网红2.mkv" }),
    item({ name: "绝世网红1.mkv" }), item({ name: "poster.jpg" }),
  ];
  const group = groupSeries(items, "绝世网红");
  assert.ok(group);
  assert.equal(group.title, "绝世网红");
  assert.equal(group.episodes.length, 3);
  assert.deepEqual(group.episodes.map((entry) => entry.episode), [1, 2, 10]);
  assert.equal(episodeLabel(group.episodes[2]), "S01E10");
  assert.equal(groupSeries([item({ name: "Movie.2019.mkv" }), item({ name: "Other.mkv" })], "Movies"), null);
});
