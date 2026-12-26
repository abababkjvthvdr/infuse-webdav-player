import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { getVersion } from "@tauri-apps/api/app";

import { useI18n } from "../i18n";
import logoUrl from "../assets/logo.png";
import { commandError, readableFileName } from "../player-state";
import type { MediaItem, MediaSortMode, ServerSource } from "../server-state";
import {
  coverCandidateFor,
  isPlayable,
  isSubtitleFile,
  isVideoFile,
  sortMediaItems,
  serverErrorMessage,
  groupSeriesList,
  episodeLabel,
  parseEpisodeNumber,
  seasonFolderNumber,
  splitSeasonFolder,
  seriesContextFor,
  naturalCompare,
  showTitleFromFileName,
  episodesForShow,
} from "../server-state";
import type { SeriesGroup } from "../server-state";
import type { HistoryEntry } from "../library-state";
import type { CatalogEntry, CatalogPart } from "../catalog-state";
import type { Favorite } from "../favorites-state";
import {
  itemMetaKey,
  seriesMetaKey,
  type MetaOverride,
} from "../metadata-state";
import MetadataSheet from "./MetadataSheet";
import {
  formatHistorySubtitle,
  formatRelativeTime,
  historyProgress,
  isCompleted,
} from "../library-state";

type Tab = "home" | "servers" | "browse" | "history" | "settings" | "search";
type ViewMode = "grid" | "list";

interface Crumb {
  path: string;
  name: string;
}

/** One set of files that describe the same title twice (backend payload). */
interface DuplicateCopy {
  serverId: string;
  itemId: string;
  name: string;
  folder: string;
  size: number;
}

interface DuplicateGroup {
  title: string;
  copies: DuplicateCopy[];
}

interface OpenListStatus {
  running: boolean;
  ready: boolean;
  port: number;
  installed: boolean;
  username: string;
  webdavUrl: string;
  webUrl: string;
  autoStart: boolean;
  runInBackground: boolean;
  password: string;
  error: string | null;
}

interface OpenListSettings {
  port: number;
  runInBackground: boolean;
  autoStart: boolean;
  password: string;
  webdavEntryInstalled: boolean;
}

interface DiagnosticsProbe {
  kind: string;
  ok: boolean;
  elapsedMs: number;
  errorCode: string | null;
}

interface DiagnosticsReport {
  generatedAtUnix: number;
  appVersion: string;
  os: string;
  architecture: string;
  playerAvailable: boolean;
  playerConnected: boolean;
  playerReady: boolean;
  playerIdle: boolean;
  playerPaused: boolean | null;
  openlistRunning: boolean;
  openlistReady: boolean;
  openlistInstalled: boolean;
  openlistPort: number;
  servers: DiagnosticsProbe[];
  recentErrorCounts: Record<string, number>;
  recentErrors: string[];
  privacy: string;
}

interface FormState {
  kind: "webdav" | "smb";
  name: string;
  host: string;
  port: string;
  path: string;
  https: boolean;
  username: string;
  password: string;
}

const LAST_SERVER_KEY = "brushplayer.lastServerId";
const VIEW_KEY = "brushplayer.libraryView";
const SORT_KEY = "brushplayer.librarySort";
const POSTER_KEY = "brushplayer.libraryPosters";
const MOUSE_KEY = "brushplayer.mouseClickPause";

const EMPTY_FORM: FormState = {
  kind: "webdav",
  name: "",
  host: "",
  port: "5244",
  path: "/dav",
  https: false,
  username: "",
  password: "",
};

function stored<T extends string>(key: string, allowed: readonly T[], fallback: T): T {
  try {
    const value = window.localStorage.getItem(key);
    return value !== null && (allowed as readonly string[]).includes(value) ? (value as T) : fallback;
  } catch {
    return fallback;
  }
}

function saveStored(key: string, value: string) {
  try {
    window.localStorage.setItem(key, value);
  } catch {
    // localStorage can be unavailable in sandboxed webviews.
  }
}

function composeBaseUrl(form: FormState): string {
  const host = form.host.trim();
  const port = form.port.trim();
  let path = form.path.trim() || "/dav";
  if (!path.startsWith("/")) path = `/${path}`;
  if (form.kind === "smb") {
    const share = form.path.trim().replace(/^\/+|\/+$/g, "");
    return `smb://${host}${port && port !== "445" ? `:${port}` : ""}/${share}`;
  }
  return `${form.https ? "https" : "http"}://${host}${port ? `:${port}` : ""}${path}`;
}

function actionMessage(error: unknown, t: (key: string) => string): string {
  if (typeof error === "object" && error !== null && "code" in error) return serverErrorMessage(error, t);
  return commandError(error).message;
}

function decodeLabel(path: string): string {
  try {
    return decodeURIComponent(path).split("/").filter(Boolean).pop() ?? path;
  } catch {
    return path;
  }
}

function initials(name: string): string {
  const clean = name.trim();
  return clean ? clean.slice(0, 1).toUpperCase() : "?";
}

function toneFor(name: string): number {
  let hash = 0;
  for (let i = 0; i < name.length; i += 1) hash = (hash * 31 + name.charCodeAt(i)) >>> 0;
  return hash % 6;
}

/**
 * Aggressive key for "this is the same title". The home wall kept showing the
 * same show twice because two catalog rows differed only by invisible details:
 * a trailing space, a full-width space, punctuation, a "(2026)" year or a
 * "第一季" suffix. Those are stripped here so one title = one poster.
 */
function titleKey(name: string): string {
  return name
    .toLowerCase()
    // invisible characters: zero-width, BOM, NBSP, ideographic space
    .replace(/[\u200b-\u200f\u202a-\u202e\u2060-\u206f\ufeff]/g, "")
    .replace(/[\s\u00a0\u3000]+/g, "")
    // surround punctuation and separators
    .replace(/[·・.。,:，;；!！?？'"“”‘’()（）\[\]【】《》<>‹›\-_/\\|~〜]/g, "")
    // a trailing year or season marker is not part of the title
    .replace(/[（(]?(19|20)\d{2}[)）]?$/g, "")
    .replace(/(第[一二三四五六七八九十百\d]+季|season\d+|s\d{1,2})$/g, "");
}

function dedupeMedia(items: MediaItem[]): MediaItem[] {
  const seen = new Set<string>();
  const out: MediaItem[] = [];
  for (const item of items) {
    if (seen.has(item.id)) continue;
    seen.add(item.id);
    out.push(item);
  }
  return out;
}

// Collapse catalog rows that describe the same card. Used whenever the list is
// loaded or rebuilt, so a duplicate can never reach the poster wall even if the
// stored catalog or a scan result carries one.
function dedupeCatalog(entries: CatalogEntry[]): CatalogEntry[] {
  const best = new Map<string, CatalogEntry>();
  const seenItem = new Set<string>();
  for (const entry of entries) {
    const itemKey = `${entry.serverId ?? ""}|${entry.itemId ?? ""}`;
    if (seenItem.has(itemKey)) continue;
    seenItem.add(itemKey);
    const key = `${entry.kind}|${entry.serverId ?? ""}|${titleKey(entry.title)}`;
    const existing = best.get(key);
    if (!existing) {
      best.set(key, entry);
      continue;
    }
    // Two rows of one film: keep the one that knows about its instalments,
    // otherwise a rescan could leave the card without its 第1部/第2部 list.
    const richer = (entry.parts?.length ?? 0) > (existing.parts?.length ?? 0);
    if (entry.episodes > existing.episodes || (richer && existing.kind === "movie")) {
      best.set(key, entry);
    }
  }
  return [...best.values()];
}

// Cover bytes arrive as a data URL from the Rust WebDAV client. Cache across
// navigation so returning to a folder does not re-download every poster.
const COVER_CACHE = new Map<string, string | null>();
const COVER_PENDING = new Map<string, Promise<string | null>>();
const TMDB_CACHE = new Map<string, string | null>();
const TMDB_PENDING = new Map<string, Promise<string | null>>();

function useCover(serverId: string, coverPath: string | null): { src: string | null; loading: boolean } {
  const key = coverPath ? `${serverId}:${coverPath}` : "";
  const [src, setSrc] = useState<string | null>(() => (key ? COVER_CACHE.get(key) ?? null : null));
  const [loading, setLoading] = useState(false);

  useEffect(() => {
    if (!coverPath) {
      setSrc(null);
      setLoading(false);
      return;
    }
    if (COVER_CACHE.has(key)) {
      setSrc(COVER_CACHE.get(key) ?? null);
      setLoading(false);
      return;
    }
    let alive = true;
    setLoading(true);
    let pending = COVER_PENDING.get(key);
    if (!pending) {
      pending = invoke<string | null>("servers_cover", { serverId, path: coverPath, fallbackBaseUrl: null })
        .then((value) => {
          COVER_CACHE.set(key, value);
          return value;
        })
        .catch(() => {
          COVER_CACHE.set(key, null);
          return null;
        })
        .finally(() => COVER_PENDING.delete(key));
      COVER_PENDING.set(key, pending);
    }
    void pending.then((value) => {
      if (alive) {
        setSrc(value);
        setLoading(false);
      }
    });
    return () => {
      alive = false;
    };
  }, [serverId, coverPath, key]);

  return { src, loading };
}

function useTmdbPoster(
  name: string | null,
  context: string,
  isDirectory: boolean,
  enabled: boolean,
): { src: string | null; loading: boolean } {
  const key = name ? `${name}\u0000${context}\u0000${isDirectory ? "d" : "f"}` : "";
  const [src, setSrc] = useState<string | null>(() => (key ? TMDB_CACHE.get(key) ?? null : null));
  const [loading, setLoading] = useState(false);

  useEffect(() => {
    if (!enabled || !name || key === "") {
      setSrc(null);
      setLoading(false);
      return;
    }
    if (TMDB_CACHE.has(key)) {
      setSrc(TMDB_CACHE.get(key) ?? null);
      setLoading(false);
      return;
    }
    let alive = true;
    setLoading(true);
    let pending = TMDB_PENDING.get(key);
    if (!pending) {
      pending = invoke<string | null>("tmdb_poster", { name, context, isDirectory })
        .then((value) => {
          TMDB_CACHE.set(key, value);
          return value;
        })
        .catch(() => {
          TMDB_CACHE.set(key, null);
          return null;
        })
        .finally(() => TMDB_PENDING.delete(key));
      TMDB_PENDING.set(key, pending);
    }
    void pending.then((value) => {
      if (alive) {
        setSrc(value);
        setLoading(false);
      }
    });
    return () => {
      alive = false;
    };
  }, [name, context, isDirectory, enabled, key]);

  return { src, loading };
}

const SEASON_CACHE = new Map<string, string | null>();
const SEASON_PENDING = new Map<string, Promise<string | null>>();

/** Forget every cached TMDB poster so a new API key is used on the next load.
 *  Called from Settings after the user saves a key. */
export function clearTmdbPosterCache(): void {
  TMDB_CACHE.clear();
  TMDB_PENDING.clear();
  SEASON_CACHE.clear();
  SEASON_PENDING.clear();
}

/** Season artwork: "s02" must show season 2's poster, not the show's. */
function useTmdbSeasonPoster(
  name: string | null,
  context: string,
  season: number | null,
  enabled: boolean,
): { src: string | null; loading: boolean } {
  const key = name && season !== null ? `${name}\u0000${context}\u0000${season}` : "";
  const [src, setSrc] = useState<string | null>(() => (key ? SEASON_CACHE.get(key) ?? null : null));
  const [loading, setLoading] = useState(false);

  useEffect(() => {
    if (!enabled || !name || season === null || key === "") {
      setSrc(null);
      setLoading(false);
      return;
    }
    if (SEASON_CACHE.has(key)) {
      setSrc(SEASON_CACHE.get(key) ?? null);
      setLoading(false);
      return;
    }
    let alive = true;
    setLoading(true);
    let pending = SEASON_PENDING.get(key);
    if (!pending) {
      pending = invoke<string | null>("tmdb_season_poster", { name, context, season })
        .then((value) => {
          SEASON_CACHE.set(key, value);
          return value;
        })
        .catch(() => {
          SEASON_CACHE.set(key, null);
          return null;
        })
        .finally(() => SEASON_PENDING.delete(key));
      SEASON_PENDING.set(key, pending);
    }
    void pending.then((value) => {
      if (alive) {
        setSrc(value);
        setLoading(false);
      }
    });
    return () => {
      alive = false;
    };
  }, [name, context, season, enabled, key]);

  return { src, loading };
}

interface MediaInfo {
  container: string | null;
  videoCodec: string | null;
  videoProfile: string | null;
  videoBitrate: number | null;
  width: number | null;
  height: number | null;
  fps: number | null;
  bitDepth: number | null;
  hdr: string | null;
  color: string | null;
  audioCodec: string | null;
  audioProfile: string | null;
  channels: string | null;
  samplerate: number | null;
  audioBitrate: number | null;
  audioBitDepth: number | null;
  subtitleCount: number | null;
  subtitleLanguages: string[];
  chapterCount: number | null;
  duration: number | null;
  fileSize: number | null;
  overallBitrate: number | null;
}

const INFO_CACHE = new Map<string, MediaInfo | null>();
const INFO_PENDING = new Map<string, Promise<MediaInfo | null>>();

function useMediaProbe(serverId: string | null, itemId: string | null) {
  const key = serverId && itemId ? `${serverId}:${itemId}` : "";
  const [info, setInfo] = useState<MediaInfo | null>(() => (key ? INFO_CACHE.get(key) ?? null : null));
  const [loading, setLoading] = useState(false);

  useEffect(() => {
    if (!key || !serverId || !itemId) {
      setInfo(null);
      setLoading(false);
      return;
    }
    if (INFO_CACHE.has(key)) {
      setInfo(INFO_CACHE.get(key) ?? null);
      setLoading(false);
      return;
    }
    let alive = true;
    setLoading(true);
    let pending = INFO_PENDING.get(key);
    if (!pending) {
      pending = invoke<MediaInfo | null>("media_probe", { serverId, itemId })
        .then((value) => {
          INFO_CACHE.set(key, value);
          return value;
        })
        .catch(() => {
          INFO_CACHE.set(key, null);
          return null;
        })
        .finally(() => INFO_PENDING.delete(key));
      INFO_PENDING.set(key, pending);
    }
    void pending.then((value) => {
      if (alive) {
        setInfo(value);
        setLoading(false);
      }
    });
    return () => {
      alive = false;
    };
  }, [serverId, itemId, key]);

  return { info, loading };
}

const formatBitrate = (value: number | null): string | null => {
  if (!value || value <= 0) return null;
  return value >= 1000 ? `${(value / 1000).toFixed(2)} Mbps` : `${Math.round(value)} kbps`;
};

const formatSize = (value: number | null): string | null => {
  if (!value || value <= 0) return null;
  const units = ["B", "KB", "MB", "GB", "TB"];
  let size = value;
  let unit = 0;
  while (size >= 1024 && unit < units.length - 1) {
    size /= 1024;
    unit += 1;
  }
  return `${size.toFixed(size >= 10 || unit === 0 ? 0 : 1)} ${units[unit]}`;
};

const formatClock = (value: number | null): string | null => {
  if (!value || value <= 0) return null;
  const total = Math.round(value);
  const hours = Math.floor(total / 3600);
  const minutes = Math.floor((total % 3600) / 60);
  const seconds = total % 60;
  return hours > 0
    ? `${hours}:${String(minutes).padStart(2, "0")}:${String(seconds).padStart(2, "0")}`
    : `${minutes}:${String(seconds).padStart(2, "0")}`;
};

function MediaInfoBlock({
  serverId,
  itemId,
  header,
}: {
  serverId: string;
  itemId: string;
  header?: React.ReactNode;
}) {
  const { t } = useI18n();
  const { info, loading } = useMediaProbe(serverId, itemId);
  const [open, setOpen] = useState(false);
  if (!info && !loading) return null;
  const summary = info
    ? [info.container, info.width && info.height ? `${info.width}×${info.height}` : null, info.videoCodec, info.audioCodec]
        .filter(Boolean)
        .join(" · ")
    : "";
  const rows: [string, string | null][] = info
    ? [
        [t("media.container"), info.container],
        [t("media.overall.bitrate"), formatBitrate(info.overallBitrate)],
        [t("media.duration"), formatClock(info.duration)],
        [t("media.size"), formatSize(info.fileSize)],
        [t("media.video.codec"), info.videoCodec],
        [t("media.video.profile"), info.videoProfile],
        [t("media.resolution"), info.width && info.height ? `${info.width}×${info.height}` : null],
        [t("media.fps"), info.fps ? `${info.fps.toFixed(2)} fps` : null],
        [t("media.bitdepth"), info.bitDepth ? `${info.bitDepth}-bit` : null],
        [t("media.hdr"), info.hdr],
        [t("media.color"), info.color],
        [t("media.video.bitrate"), formatBitrate(info.videoBitrate)],
        [t("media.audio.codec"), info.audioCodec],
        [t("media.audio.profile"), info.audioProfile],
        [t("media.audio.channels"), info.channels],
        [t("media.audio.samplerate"), info.samplerate ? `${info.samplerate} Hz` : null],
        [t("media.audio.bitdepth"), info.audioBitDepth ? `${info.audioBitDepth}-bit` : null],
        [t("media.audio.bitrate"), formatBitrate(info.audioBitrate)],
        [
          t("media.subtitles"),
          info.subtitleCount
            ? `${info.subtitleCount}${info.subtitleLanguages.length ? ` · ${info.subtitleLanguages.join(" / ")}` : ""}`
            : null,
        ],
        [t("media.chapters"), info.chapterCount ? String(info.chapterCount) : null],
      ].filter((row): row is [string, string] => Boolean(row[1]))
    : [];
  return (
    <div className="lib-media-info">
      <button
        type="button"
        className={`lib-media-toggle ${open ? "active" : ""}`}
        onClick={() => setOpen((value) => !value)}
        aria-expanded={open}
      >
        <span className="lib-media-chevron" aria-hidden="true">{open ? "▾" : "▸"}</span>
        <span>{t("media.info")}</span>
        {!open && summary && <small>{summary}</small>}
      </button>
      {open && header}
      {open && loading && !info && <p className="lib-muted">{t("media.probing")}</p>}
      {open && rows.length > 0 && (
        <div className="lib-media-grid">
          {rows.map(([label, value]) => (
            <span key={label} className="lib-media-cell">
              <small>{label}</small>
              <strong>{value}</strong>
            </span>
          ))}
        </div>
      )}
    </div>
  );
}

interface TmdbDetails {
  title: string;
  originalTitle: string;
  overview: string;
  year: string | null;
  rating: number;
  poster: string | null;
  cast: { name: string; character: string }[];
}

const DETAILS_CACHE = new Map<string, TmdbDetails | null>();
const DETAILS_PENDING = new Map<string, Promise<TmdbDetails | null>>();

function useTmdbDetails(
  name: string | null,
  context: string,
  isDirectory: boolean,
  mediaType: "movie" | "tv" | null = null,
): TmdbDetails | null {
  const key = name ? `${name}\u0000${context}\u0000${isDirectory ? "d" : "f"}\u0000${mediaType ?? ""}` : "";
  const [details, setDetails] = useState<TmdbDetails | null>(() => (key ? DETAILS_CACHE.get(key) ?? null : null));
  useEffect(() => {
    if (!name || key === "") {
      setDetails(null);
      return;
    }
    if (DETAILS_CACHE.has(key)) {
      setDetails(DETAILS_CACHE.get(key) ?? null);
      return;
    }
    let alive = true;
    let pending = DETAILS_PENDING.get(key);
    if (!pending) {
      pending = invoke<TmdbDetails | null>("tmdb_details", { name, context, isDirectory, mediaType })
        .then((value) => {
          DETAILS_CACHE.set(key, value);
          return value;
        })
        .catch(() => {
          DETAILS_CACHE.set(key, null);
          return null;
        })
        .finally(() => DETAILS_PENDING.delete(key));
      DETAILS_PENDING.set(key, pending);
    }
    void pending.then((value) => { if (alive) setDetails(value); });
    return () => { alive = false; };
  }, [name, context, isDirectory, mediaType, key]);
  return details;
}

function Poster({
  name,
  serverId,
  coverPath,
  kind,
  progress,
  completed,
  contextName = "",
  tmdbDirectory = false,
  overridePoster = null,
  season = null,
  className = "",
}: {
  name: string;
  serverId?: string;
  coverPath?: string | null;
  kind: "folder" | "video" | "subtitle" | "series";
  progress?: number;
  completed?: boolean;
  contextName?: string;
  tmdbDirectory?: boolean;
  /** User-edited artwork; wins over local covers and TMDB. */
  overridePoster?: string | null;
  /** Single season to fetch artwork for (season folders). */
  season?: number | null;
  className?: string;
}) {
  const { t } = useI18n();
  const cover = useCover(serverId ?? "", coverPath ?? null);
  // Folders never guess a poster from their name: an empty or generic folder
  // would otherwise show an unrelated show. Posters come from filenames —
  // except a season folder ("s02"), whose artwork is unambiguous.
  const tmdbEligible = kind === "video" || kind === "series" || (kind === "folder" && season !== null);
  const tmdb = useTmdbPoster(
    tmdbEligible && season === null ? name : null,
    contextName,
    tmdbDirectory,
    tmdbEligible && season === null && !coverPath,
  );
  const seasonArt = useTmdbSeasonPoster(
    tmdbEligible && season !== null ? name : null,
    contextName,
    season,
    tmdbEligible && !coverPath,
  );
  const [failed, setFailed] = useState(false);
  const src = overridePoster ?? cover.src ?? seasonArt.src ?? tmdb.src;
  const showImage = src !== null && !failed;
  return (
    <div className={`lib-poster tone-${toneFor(name)} ${className}`}>
      {showImage ? (
        <img
          className="lib-poster-img"
          src={src ?? ""}
          alt=""
          loading="lazy"
          decoding="async"
          onError={() => setFailed(true)}
        />
      ) : (
        <div className={`lib-poster-placeholder kind-${kind}`}>
          {kind === "folder" || kind === "series" ? (
            <svg viewBox="0 0 24 24" aria-hidden="true">
              <path d="M3.5 6.5 A1.5 1.5 0 0 1 5 5 H9.5 L11.5 7.5 H19 A1.5 1.5 0 0 1 20.5 9 V17.5 A1.5 1.5 0 0 1 19 19 H5 A1.5 1.5 0 0 1 3.5 17.5 Z" fill="currentColor" />
            </svg>
          ) : kind === "subtitle" ? (
            <span className="lib-poster-cc">CC</span>
          ) : (
            <span className="lib-poster-initial">{initials(name)}</span>
          )}
        </div>
      )}
      {(cover.loading || tmdb.loading) && <span className="lib-poster-skeleton" aria-hidden="true" />}
      <span className={`lib-poster-kind ${kind}`}>
        {kind === "folder" ? t("library.kind.folder") : kind === "series" ? t("library.kind.series") : kind === "subtitle" ? t("library.kind.subtitle") : t("library.kind.video")}
      </span>
      {typeof progress === "number" && progress > 0 && (
        <span className="lib-card-progress">
          <span style={{ width: `${Math.min(progress, 1) * 100}%` }} />
        </span>
      )}
      {completed && <span className="lib-card-completed">{t("library.completed")}</span>}
    </div>
  );
}

function MediaCard({
  item,
  serverId,
  coverPath,
  contextName,
  onOpen,
  onInfo,
  onEdit,
  onContextMenu,
  progress,
  override,
}: {
  item: MediaItem;
  serverId: string;
  coverPath: string | null;
  contextName: string;
  onOpen: () => void;
  onInfo: () => void;
  onEdit: () => void;
  onContextMenu?: (event: React.MouseEvent) => void;
  progress?: number;
  override: MetaOverride | null;
}) {
  const { t } = useI18n();
  const kind = item.isDirectory ? "folder" : isSubtitleFile(item.name) ? "subtitle" : "video";
  // A "s02" folder shows season 2 of its show, not a guess from the name.
  const folderSeason = item.isDirectory ? seasonFolderNumber(item.name) : null;
  const posterName = folderSeason !== null && contextName ? contextName : item.name;
  return (
    <button type="button" className="lib-card" onClick={onOpen} onContextMenu={onContextMenu} title={item.name}>
      <Poster
        name={posterName}
        serverId={serverId}
        coverPath={coverPath}
        kind={kind}
        progress={progress}
        contextName={contextName}
        tmdbDirectory={item.isDirectory}
        overridePoster={override?.poster ?? null}
        season={folderSeason}
      />
      <span className="lib-card-title">{override?.title || item.name}</span>
      <span className="lib-card-meta">
        {item.isDirectory ? t("library.kind.folder") : kind === "subtitle" ? t("library.kind.subtitle") : t("library.kind.video")}
      </span>
      <span
        className="lib-card-edit"
        role="button"
        tabIndex={0}
        title={t("metadata.edit")}
        onClick={(event) => { event.stopPropagation(); onEdit(); }}
        onKeyDown={(event) => { if (event.key === "Enter" || event.key === " ") { event.preventDefault(); event.stopPropagation(); onEdit(); } }}
      >✎</span>
      <span
          className="lib-card-info"
          role="button"
          tabIndex={0}
          title={t("library.info")}
          onClick={(event) => { event.stopPropagation(); onInfo(); }}
          onKeyDown={(event) => { if (event.key === "Enter" || event.key === " ") { event.preventDefault(); event.stopPropagation(); onInfo(); } }}
        >i</span>
    </button>
  );
}

function MediaListRow({
  item,
  onOpen,
  onContextMenu,
}: {
  item: MediaItem;
  onOpen: () => void;
  onContextMenu?: (event: React.MouseEvent) => void;
}) {
  const { t } = useI18n();
  const kind = item.isDirectory ? "folder" : isSubtitleFile(item.name) ? "subtitle" : "video";
  return (
    <button type="button" className={`lib-row ${kind}`} onClick={onOpen} onContextMenu={onContextMenu} title={item.name}>
      <span className={`lib-row-icon ${kind}`}>
        {kind === "folder" ? (
          <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M3.5 6.5 A1.5 1.5 0 0 1 5 5 H9.5 L11.5 7.5 H19 A1.5 1.5 0 0 1 20.5 9 V17.5 A1.5 1.5 0 0 1 19 19 H5 A1.5 1.5 0 0 1 3.5 17.5 Z" fill="currentColor" /></svg>
        ) : (
          <svg viewBox="0 0 24 24" aria-hidden="true"><rect x="3" y="5" width="18" height="14" rx="2" fill="none" stroke="currentColor" strokeWidth="1.6" /><path d="M10 9 L15 12 L10 15 Z" fill="currentColor" /></svg>
        )}
      </span>
      <span className="lib-row-name">{item.name}</span>
      <span className="lib-row-meta">{item.isDirectory ? "" : kind === "subtitle" ? t("library.kind.subtitle") : t("library.kind.video")}</span>
      <span className="lib-row-arrow">›</span>
    </button>
  );
}

function SeriesCard({
  group,
  serverId,
  onOpen,
  onEdit,
  override,
}: {
  group: SeriesGroup;
  serverId: string;
  onOpen: () => void;
  onEdit: () => void;
  override: MetaOverride | null;
}) {
  const { t, lang } = useI18n();
  const title = override?.title || group.title;
  const singleSeason = group.seasons.length === 1 ? group.seasons[0] : null;
  const seasonLabel = singleSeason === null
    ? `${group.seasons.length} ${t("library.seasons")}`
    : lang === "zh-Hans" || lang === "zh-Hant"
      ? `第 ${singleSeason} 季`
      : `Season ${singleSeason}`;
  return (
    <button type="button" className="lib-series-card" onClick={onOpen} title={title}>
      <Poster
        name={group.title}
        serverId={serverId}
        kind="series"
        tmdbDirectory
        overridePoster={override?.poster ?? null}
        season={singleSeason}
      />
      <span
        className="lib-card-edit"
        role="button"
        tabIndex={0}
        title={t("metadata.edit")}
        onClick={(event) => { event.stopPropagation(); onEdit(); }}
        onKeyDown={(event) => { if (event.key === "Enter" || event.key === " ") { event.preventDefault(); event.stopPropagation(); onEdit(); } }}
      >✎</span>
      <span className="lib-card-title">{title}</span>
      <span className="lib-card-meta">
        {seasonLabel} · {group.episodes.length} {t("library.episodes")}
      </span>
    </button>
  );
}

function SeriesSheet({
  group,
  serverId,
  onClose,
  onPlay,
  onPreload,
  override,
  progressOf,
}: {
  group: SeriesGroup;
  serverId: string;
  onClose: () => void;
  onPlay: (item: MediaItem, queue: string[], startIndex: number | null) => void;
  /** Hover an episode row → prewarm that episode's file in the background. */
  onPreload?: (item: MediaItem) => void;
  override: MetaOverride | null;
  /** Watched position for an episode, or null when it was never started. */
  progressOf?: (item: MediaItem) => { position: number; duration: number } | null;
}) {
  const { t, lang } = useI18n();
  const [season, setSeason] = useState(group.seasons[0] ?? 1);
  const displayTitle = override?.title || group.title;
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => { if (event.key === "Escape") onClose(); };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, [onClose]);
  const details = useTmdbDetails(displayTitle, "", true, "tv");
  const seasonLabel = lang === "zh-Hans" || lang === "zh-Hant" ? `第 ${season} 季` : `Season ${season}`;
  const episodes = group.episodes.filter((entry) => entry.season === season);
  const [probeId, setProbeId] = useState<string | null>(episodes[0]?.item.id ?? null);
  useEffect(() => {
    setProbeId(episodes[0]?.item.id ?? null);
  }, [season, group.title]);
  return (
    <div className="lib-modal-backdrop" onMouseDown={(event) => { if (event.target === event.currentTarget) onClose(); }}>
      <section className="lib-modal lib-series-modal" role="dialog" aria-modal="true" aria-label={group.title}>
        <div className="lib-series-head">
          <Poster
            name={displayTitle}
            serverId={serverId}
            kind="series"
            tmdbDirectory
            className="lib-series-poster"
            overridePoster={override?.poster ?? null}
            season={season}
          />
          <div className="lib-series-head-copy">
            <span className="lib-eyebrow">{t("library.series")}</span>
            <h2>{displayTitle}</h2>
            <p>{group.episodes.length} {t("library.episodes")} · {group.seasons.length} {t("library.seasons")} · {seasonLabel}</p>
            {(override?.overview || details?.overview) && (
              <p className="lib-detail-overview">{override?.overview || details?.overview}</p>
            )}
            {details && details.cast.length > 0 && (
              <div className="lib-cast">
                {details.cast.slice(0, 8).map((person, index) => (
                  <span key={`${person.name}-${index}`} className="lib-cast-chip">
                    {person.name}{person.character ? ` · ${person.character}` : ""}
                  </span>
                ))}
              </div>
            )}
            {probeId && (
              <MediaInfoBlock
                serverId={serverId}
                itemId={probeId}
                header={
                  <select
                    className="lib-media-episode"
                    value={probeId}
                    onChange={(event) => setProbeId(event.target.value)}
                    aria-label={t("media.episode")}
                  >
                    {episodes.map((entry) => (
                      <option key={entry.item.id} value={entry.item.id}>
                        {episodeLabel(entry)}
                      </option>
                    ))}
                  </select>
                }
              />
            )}
            <div className="lib-season-tabs">
              {group.seasons.map((value) => (
                <button
                  key={value}
                  type="button"
                  className={value === season ? "active" : ""}
                  onClick={() => setSeason(value)}
                >
                  {lang === "zh-Hans" || lang === "zh-Hant" ? `第 ${value} 季` : `Season ${value}`}
                </button>
              ))}
            </div>
          </div>
          <button type="button" className="lib-round-button" onClick={onClose} title={t("library.cancel")}>×</button>
        </div>
        <div className="lib-sheet-back">
          <button type="button" className="lib-button ghost small" onClick={onClose}>
            ‹ {t("browser.back")}
          </button>
        </div>
        <div className="lib-episode-list">
          {episodes.map((entry) => (
            <button
              key={entry.item.id}
              type="button"
              className="lib-episode-row"
              onMouseEnter={() => onPreload?.(entry.item)}
              onClick={() => {
                // The whole show goes into the playlist; playback starts here.
                const index = group.episodes.findIndex((value) => value.item.id === entry.item.id);
                const queue = group.episodes.map((value) => value.item.id);
                onPlay(entry.item, queue, index >= 0 ? index : null);
              }}
            >
              <span className="lib-episode-number">{episodeLabel(entry)}</span>
              <span className="lib-episode-name">{entry.item.name}</span>
              {(() => {
                // Per-episode progress: the show's own sheet is the only place
                // where "which episode am I on" is answerable at a glance.
                const seen = progressOf?.(entry.item);
                if (!seen || seen.duration <= 0) return null;
                const percent = Math.min(100, Math.max(0, (seen.position / seen.duration) * 100));
                const remaining = Math.max(0, seen.duration - seen.position);
                const minutes = Math.floor(remaining / 60);
                const label = percent >= 97
                  ? t("library.episode.watched")
                  : `${t("library.episode.left")} ${minutes} ${t("library.minutes")}`;
                return (
                  <span className="lib-episode-progress" title={`${percent.toFixed(0)}%`}>
                    <span className="lib-episode-progress-text">{label}</span>
                    <span className="lib-episode-progress-track" aria-hidden="true">
                      <span className="lib-episode-progress-fill" style={{ width: `${percent}%` }} />
                    </span>
                  </span>
                );
              })()}
              <span className="lib-row-arrow">›</span>
            </button>
          ))}
        </div>
      </section>
    </div>
  );
}

function MoviePartsSheet({
  title,
  parts,
  serverId,
  year,
  onClose,
  onPlay,
  onPreload,
}: {
  title: string;
  parts: CatalogPart[];
  serverId: string;
  year: string | null;
  onClose: () => void;
  onPlay: (part: CatalogPart) => void;
  /** Hover a part row → prewarm that part's file in the background. */
  onPreload?: (part: CatalogPart) => void;
}) {
  const { t } = useI18n();
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => { if (event.key === "Escape") onClose(); };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, [onClose]);
  return (
    <div className="lib-modal-backdrop" onMouseDown={(event) => { if (event.target === event.currentTarget) onClose(); }}>
      <section className="lib-modal lib-series-modal" role="dialog" aria-modal="true" aria-label={title}>
        <div className="lib-series-head">
          <Poster
            name={title}
            serverId={serverId}
            kind="video"
            tmdbDirectory
            className="lib-series-poster"
          />
          <div className="lib-series-head-copy">
            <span className="lib-eyebrow">{t("library.movies")}</span>
            <h2>{title}</h2>
            <p>
              {parts.length} {t("library.parts")}
              {year ? ` · ${year}` : ""}
            </p>
            <p className="lib-detail-overview">{t("library.parts.hint")}</p>
          </div>
          <button type="button" className="lib-round-button" onClick={onClose} title={t("library.cancel")}>×</button>
        </div>
        <div className="lib-episode-list">
          {parts.map((part) => (
            <button
              key={part.itemId}
              type="button"
              className="lib-episode-row"
              onMouseEnter={() => onPreload?.(part)}
              onClick={() => onPlay(part)}
            >
              <span className="lib-episode-number">
                {t("library.part")} {part.part}
              </span>
              <span className="lib-episode-name">{part.itemName}</span>
              <span className="lib-row-arrow">›</span>
            </button>
          ))}
        </div>
      </section>
    </div>
  );
}

function DetailSheet({
  item,
  contextName,
  serverId,
  onClose,
  onPlay,
  override,
}: {
  item: MediaItem;
  contextName: string;
  serverId: string;
  onClose: () => void;
  onPlay: () => void;
  override: MetaOverride | null;
}) {
  const { t } = useI18n();
  // Single files are movies, numbered files are episodes: searching the right
  // endpoint keeps the overview and cast accurate for both.
  const kind: "movie" | "tv" | null = item.isDirectory
    ? null
    : parseEpisodeNumber(item.name) !== null ? "tv" : "movie";
  const details = useTmdbDetails(override?.title || item.name, contextName, item.isDirectory, kind);
  return (
    <div className="lib-modal-backdrop" onMouseDown={(event) => { if (event.target === event.currentTarget) onClose(); }}>
      <section className="lib-modal lib-detail-modal" role="dialog" aria-modal="true" aria-label={item.name}>
        <div className="lib-series-head">
          <Poster
            name={item.name}
            serverId={serverId}
            kind={item.isDirectory ? "folder" : "video"}
            contextName={contextName}
            tmdbDirectory={item.isDirectory}
            className="lib-series-poster"
            overridePoster={override?.poster ?? null}
          />
          <div className="lib-series-head-copy">
            <span className="lib-eyebrow">{item.isDirectory ? t("library.kind.folder") : t("library.kind.video")}</span>
            <h2>{override?.title || details?.title || item.name}</h2>
            {details?.originalTitle && details.originalTitle !== details.title && <p className="lib-original-title">{details.originalTitle}</p>}
            <p>
              {(override?.year || details?.year) && `${override?.year || details?.year} · `}
              {details && details.rating > 0 ? `★ ${details.rating.toFixed(1)}` : ""}
            </p>
            <p className="lib-file-name">{item.name}</p>
            {(override?.overview || details?.overview) && (
              <p className="lib-detail-overview">{override?.overview || details?.overview}</p>
            )}
            {details && details.cast.length > 0 && (
              <>
                <p className="lib-detail-label">{t("library.cast")}</p>
                <div className="lib-cast">
                  {details.cast.map((person, index) => (
                    <span key={`${person.name}-${index}`} className="lib-cast-chip">
                      {person.name}{person.character ? ` · ${person.character}` : ""}
                    </span>
                  ))}
                </div>
              </>
            )}
            {!item.isDirectory && <MediaInfoBlock serverId={serverId} itemId={item.id} />}
            <div className="lib-modal-actions">
              <button type="button" className="lib-button accent" onClick={onPlay}>
                {item.isDirectory ? t("library.open") : t("library.play")}
              </button>
              <button type="button" className="lib-button ghost" onClick={onClose}>{t("library.cancel")}</button>
            </div>
          </div>
          <button type="button" className="lib-round-button" onClick={onClose} title={t("library.cancel")}>×</button>
        </div>
      </section>
    </div>
  );
}

export interface LibraryScreenProps {
  playerActive: boolean;
  onPlayServer: (
    server: ServerSource,
    item: MediaItem,
    folderPath: string,
    queue: string[],
    deriveQueue: boolean,
    startIndex?: number | null,
    startAt?: number | null,
    returnTo?: { serverId: string; path: string } | null,
    fallbackBaseUrl?: string | null,
  ) => Promise<void>;
  onPlayHistory: (path: string) => Promise<void>;
  onShowPlayer: () => void;
  /** Start mpv early so clicking play does not pay the spawn cost. */
  onWarmPlayer?: () => void;
  /** Increments every time the library comes back to the front; the home
   *  history list must show what was just played. */
  libraryEpoch?: number;
  /** Folder playback started from, so finishing returns to that folder. */
  returnTarget?: { serverId: string; path: string } | null;
}

export default function LibraryScreen({ playerActive, onPlayServer, onPlayHistory, onShowPlayer, onWarmPlayer, libraryEpoch = 0, returnTarget = null }: LibraryScreenProps) {
  const { t, lang, setLang } = useI18n();
  // Hover prewarm: the backend reads only the first few MiB of the hovered file
  // into the OS/WebDAV cache. It never touches mpv, so a sweep across a long
  // episode list cannot disturb what is playing. Fire-and-forget and deduped.
  const preloadItem = useCallback((serverId: string, itemId: string, fallbackBaseUrl?: string | null) => {
    void invoke("preload_item", { serverId, itemId, fallbackBaseUrl: fallbackBaseUrl ?? null }).catch(() => {});
  }, []);
  const preloadPath = useCallback((path: string) => {
    void invoke("preload_path", { path }).catch(() => {});
  }, []);
  const [tab, setTab] = useState<Tab>("home");
  const [servers, setServers] = useState<ServerSource[]>([]);
  const [serversError, setServersError] = useState<string | null>(null);
  const [history, setHistory] = useState<HistoryEntry[]>([]);
  const [historyError, setHistoryError] = useState<string | null>(null);
  const [activeServer, setActiveServer] = useState<ServerSource | null>(null);
  const [crumbs, setCrumbs] = useState<Crumb[]>([]);
  const [items, setItems] = useState<MediaItem[]>([]);
  const [loading, setLoading] = useState(false);
  const [browseError, setBrowseError] = useState<string | null>(null);
  const [sortMode, setSortMode] = useState<MediaSortMode>(() => stored(SORT_KEY, ["name", "modified", "size"] as const, "name"));
  // Newest first by default. Sorting "by modified time" ascending put the oldest
  // file on top, which is never what a media browser should show first, so the
  // direction follows the chosen mode: dates read newest-first, names A-Z.
  const [sortAscending, setSortAscending] = useState(true);
  const [viewMode, setViewMode] = useState<ViewMode>(() => stored(VIEW_KEY, ["grid", "list"] as const, "grid"));
  // Poster mode = Infuse-style wall (posters, show cards, detail sheets).
  // Off = plain file manager: a list of files, one click plays.
  const [posterMode, setPosterMode] = useState<boolean>(() => stored(POSTER_KEY, ["on", "off"] as const, "on") === "on");
  // What the X button does right now ("ask" until the user remembers).
  const [closeChoice, setCloseChoice] = useState<"minimize" | "quit" | null>(null);
  const [assocMessage, setAssocMessage] = useState<string | null>(null);
  const [logPath, setLogPath] = useState<string | null>(null);
  const [displayInfo, setDisplayInfo] = useState<string | null>(null);
  // TMDB key: lives here in the library settings, not in the player overlay.
  const [tmdbKey, setTmdbKey] = useState("");
  const [tmdbState, setTmdbState] = useState<"idle" | "saving" | "saved" | "failed">("idle");
  const [tmdbLoaded, setTmdbLoaded] = useState(false);
  // Official dandanplay danmaku credentials: same Settings tab, local only.
  const [danmakuAppId, setDanmakuAppId] = useState("");
  const [danmakuAppSecret, setDanmakuAppSecret] = useState("");
  const [danmakuState, setDanmakuState] = useState<"idle" | "saving" | "saved" | "failed">("idle");
  const [danmakuLoaded, setDanmakuLoaded] = useState(false);
  // OpenList service controls live on the app's Settings tab.
  const [openlist, setOpenlist] = useState<OpenListStatus | null>(null);
  const [openlistPort, setOpenlistPort] = useState("5244");
  const [openlistPassword, setOpenlistPassword] = useState("admin");
  const [openlistAutoStart, setOpenlistAutoStart] = useState(true);
  const [openlistBackground, setOpenlistBackground] = useState(true);
  const [openlistBusy, setOpenlistBusy] = useState(false);
  const [openlistMessage, setOpenlistMessage] = useState("");
  const [openlistError, setOpenlistError] = useState("");
  const [diagnostics, setDiagnostics] = useState<DiagnosticsReport | null>(null);
  const [diagnosticsBusy, setDiagnosticsBusy] = useState(false);
  const [diagnosticsExportBusy, setDiagnosticsExportBusy] = useState(false);
  const [diagnosticsCopyBusy, setDiagnosticsCopyBusy] = useState(false);
  const [diagnosticsFolderBusy, setDiagnosticsFolderBusy] = useState(false);
  const [diagnosticsMessage, setDiagnosticsMessage] = useState("");
  const [diagnosticsError, setDiagnosticsError] = useState("");
  const diagnosticsAutoRun = useRef(false);
  // Duplicate detection: titles that exist more than once on the server.
  const [duplicates, setDuplicates] = useState<DuplicateGroup[] | null>(null);
  const [dupScanning, setDupScanning] = useState(false);
  const [dupMessage, setDupMessage] = useState<string | null>(null);
  const [mouseClickPause, setMouseClickPause] = useState<boolean>(
    () => stored(MOUSE_KEY, ["on", "off"] as const, "on") === "on",
  );
  const [seekStep, setSeekStep] = useState<string>(
    () => stored("brushplayer.seekStep", ["5", "10", "15", "30"] as const, "5"),
  );
  const [showAll, setShowAll] = useState(false);
  const [limit, setLimit] = useState(120);
  // Library-wide search: matches the scanned catalog first (instant), then the
  // current folder listing, and finally asks the server for a deep search.
  const [query, setQuery] = useState("");
  const [searchResults, setSearchResults] = useState<MediaItem[] | null>(null);
  const [searching, setSearching] = useState(false);
  const [formOpen, setFormOpen] = useState<{ editing: ServerSource | null } | null>(null);
  const [seriesOpen, setSeriesOpen] = useState<SeriesGroup | null>(null);
  const [detailOpen, setDetailOpen] = useState<{ item: MediaItem; contextName: string } | null>(null);
  // User-edited posters/titles, keyed by server + item (or folder + show).
  const [meta, setMeta] = useState<Record<string, MetaOverride>>({});
  // Home catalog: shows/movies found by the bounded server scan.
  const [catalog, setCatalog] = useState<CatalogEntry[]>([]);
  const [scanning, setScanning] = useState(false);
  const [scanError, setScanError] = useState<string | null>(null);
  const autoScanned = useRef(false);
  const [showPreview, setShowPreview] = useState<{
    entry: CatalogEntry;
    group: SeriesGroup | null;
    loading: boolean;
  } | null>(null);
  const [editTarget, setEditTarget] = useState<{ key: string; title: string; override: MetaOverride | null } | null>(null);
  // Favorites + the right-click menu that pins/unpins a folder.
  const [favorites, setFavorites] = useState<Favorite[]>([]);
  const [ctxMenu, setCtxMenu] = useState<{ x: number; y: number; item: MediaItem } | null>(null);
  const [favMenu, setFavMenu] = useState<{ x: number; y: number; favorite: Favorite } | null>(null);
  // Movie details on the home screen ("i" on a movie card).
  const [detailEntry, setDetailEntry] = useState<CatalogEntry | null>(null);
  // A film split into several instalments ("罗小黑战记1" + "罗小黑战记2").
  const [movieParts, setMovieParts] = useState<{ entry: CatalogEntry; parts: CatalogPart[] } | null>(null);
  const [playingKey, setPlayingKey] = useState<string | null>(null);
  const [playError, setPlayError] = useState<string | null>(null);
  const [appVersion, setAppVersion] = useState("…");
  const browseToken = useRef(0);
  const scrollRef = useRef<HTMLDivElement>(null);

  const refreshServers = useCallback(() => {
    setServersError(null);
    void invoke<ServerSource[]>("servers_list")
      .then((list) => setServers(list))
      .catch((error) => setServersError(serverErrorMessage(error, t)));
  }, [t]);

  const refreshHistory = useCallback(() => {
    setHistoryError(null);
    void invoke<HistoryEntry[]>("history_list")
      .then((list) => setHistory(list))
      .catch((error) => setHistoryError(serverErrorMessage(error, t)));
  }, [t]);

  // Coming back from playback: the history rows were written by the player
  // while the library was hidden, so re-read them (twice: the final position
  // write can land a moment after the window returns).
  useEffect(() => {
    if (libraryEpoch === 0) return;
    refreshHistory();
    const timer = window.setTimeout(refreshHistory, 700);
    return () => window.clearTimeout(timer);
  }, [libraryEpoch, refreshHistory]);

  const refreshOpenlist = useCallback(async () => {
    try {
      const [status, settings] = await Promise.all([
        invoke<OpenListStatus>("openlist_status"),
        invoke<OpenListSettings>("openlist_settings_get"),
      ]);
      setOpenlist(status);
      setOpenlistPort(String(settings.port));
      setOpenlistPassword(settings.password);
      setOpenlistAutoStart(settings.autoStart);
      setOpenlistBackground(settings.runInBackground);
      setOpenlistError("");
    } catch (error) {
      setOpenlistError(String(error));
    }
  }, []);

  useEffect(() => {
    refreshServers();
    refreshHistory();
    void getVersion().then(setAppVersion).catch(() => setAppVersion("Unavailable"));
    void refreshOpenlist();
    const timer = window.setInterval(() => void refreshOpenlist(), 4000);
    return () => window.clearInterval(timer);
  }, [refreshServers, refreshHistory, refreshOpenlist]);

  const runOpenlistAction = useCallback(async (action: () => Promise<unknown>) => {
    setOpenlistBusy(true);
    setOpenlistError("");
    setOpenlistMessage("");
    try {
      await action();
      await new Promise((resolve) => window.setTimeout(resolve, 700));
      await refreshOpenlist();
    } catch (error) {
      setOpenlistError(String(error));
    } finally {
      setOpenlistBusy(false);
    }
  }, [refreshOpenlist]);

  const saveOpenlistSettings = useCallback(async () => {
    const port = Number.parseInt(openlistPort, 10);
    if (!Number.isInteger(port) || port < 1024 || port > 65535) {
      setOpenlistError("端口必须在 1024-65535 之间");
      return;
    }
    if (openlistPassword.trim().length < 6) {
      setOpenlistError("密码至少需要 6 个字符");
      return;
    }
    await runOpenlistAction(async () => {
      await invoke<OpenListSettings>("openlist_settings_set", {
        settings: {
          port,
          password: openlistPassword.trim(),
          autoStart: openlistAutoStart,
          runInBackground: openlistBackground,
        },
      });
      setOpenlistMessage("OpenList 设置已保存");
    });
  }, [openlistPort, openlistPassword, openlistAutoStart, openlistBackground, runOpenlistAction]);

  const runDiagnostics = useCallback(async () => {
    setDiagnosticsBusy(true);
    setDiagnosticsError("");
    setDiagnosticsMessage("");
    try {
      const report = await invoke<DiagnosticsReport>("diagnostics_snapshot");
      setDiagnostics(report);
    } catch {
      setDiagnosticsError(t("diagnostics.error"));
    } finally {
      setDiagnosticsBusy(false);
    }
  }, [t]);

  const exportDiagnostics = useCallback(async () => {
    setDiagnosticsExportBusy(true);
    setDiagnosticsError("");
    setDiagnosticsMessage("");
    try {
      const path = await invoke<string>("diagnostics_export");
      setDiagnosticsMessage(t("diagnostics.exported").replace("{path}", path));
    } catch {
      setDiagnosticsError(t("diagnostics.error"));
    } finally {
      setDiagnosticsExportBusy(false);
    }
  }, [t]);

  const copyDiagnostics = useCallback(async () => {
    setDiagnosticsCopyBusy(true);
    setDiagnosticsError("");
    setDiagnosticsMessage("");
    try {
      const text = await invoke<string>("diagnostics_report_text");
      await navigator.clipboard.writeText(text);
      setDiagnosticsMessage(t("diagnostics.copied"));
    } catch {
      setDiagnosticsError(t("diagnostics.copy.failed"));
    } finally {
      setDiagnosticsCopyBusy(false);
    }
  }, [t]);

  const openDiagnosticsFolder = useCallback(async () => {
    setDiagnosticsFolderBusy(true);
    setDiagnosticsError("");
    setDiagnosticsMessage("");
    try {
      const path = await invoke<string>("diagnostics_open_dir");
      setDiagnosticsMessage(t("diagnostics.folderOpened").replace("{path}", path));
    } catch {
      setDiagnosticsError(t("diagnostics.folderFailed"));
    } finally {
      setDiagnosticsFolderBusy(false);
    }
  }, [t]);

  useEffect(() => {
    // Run once on the first visit to settings; a failed check must not retry
    // in a loop (diagnostics stays null on error).
    if (tab === "settings" && !diagnosticsAutoRun.current) {
      diagnosticsAutoRun.current = true;
      void runDiagnostics();
    }
  }, [tab, runDiagnostics]);

  useEffect(() => saveStored(VIEW_KEY, viewMode), [viewMode]);
  useEffect(() => saveStored(SORT_KEY, sortMode), [sortMode]);
  useEffect(() => saveStored(POSTER_KEY, posterMode ? "on" : "off"), [posterMode]);

  useEffect(() => {
    void invoke<string | null>("display_info").then(setDisplayInfo).catch(() => {});
  }, []);

  useEffect(() => {
    void invoke<string | null>("close_choice")
      .then((value) => setCloseChoice(value === "quit" ? "quit" : value === "minimize" ? "minimize" : null))
      .catch(() => {});
  }, []);

  useEffect(() => {
    void invoke<Record<string, MetaOverride>>("metadata_all")
      .then((value) => setMeta(value ?? {}))
      .catch(() => {});
  }, []);

  useEffect(() => {
    void invoke<Favorite[]>("favorites_list")
      .then((value) => setFavorites(value ?? []))
      .catch(() => {});
  }, []);

  useEffect(() => {
    let cancelled = false;
    void Promise.all([
      invoke<CatalogEntry[]>("library_catalog"),
      invoke<ServerSource[]>("servers_list"),
    ])
      .then(([entries, configured]) => {
        if (cancelled) return;
        const normalizeUrl = (value: string) => value.trim().replace(/\/+$/, "").toLowerCase();
        const activeIds = new Set(configured.map((server) => server.id));
        const activeUrls = new Set(configured.map((server) => normalizeUrl(server.baseUrl)));
        // Discard catalog rows left behind by removed servers. This also cleans
        // the stale 28-card cache that caused duplicate home posters.
        setCatalog(dedupeCatalog((entries ?? []).filter((entry) =>
          activeIds.has(entry.serverId)
          || (entry.serverBaseUrl && activeUrls.has(normalizeUrl(entry.serverBaseUrl)))
        )));
      })
      .catch(() => {});
    return () => { cancelled = true; };
  }, []);

  useEffect(() => {
    let cancelled = false;
    void invoke<string | null>("tmdb_key_get")
      .then((value) => { if (!cancelled) setTmdbKey(value ?? ""); })
      .catch(() => {})
      .finally(() => { if (!cancelled) setTmdbLoaded(true); });
    return () => { cancelled = true; };
  }, []);

  useEffect(() => {
    let cancelled = false;
    void invoke<{ app_id?: string; app_secret?: string }>("danmaku_cred_get")
      .then((value) => {
        if (!cancelled) {
          setDanmakuAppId(value?.app_id ?? "");
          setDanmakuAppSecret(value?.app_secret ?? "");
        }
      })
      .catch(() => {})
      .finally(() => { if (!cancelled) setDanmakuLoaded(true); });
    return () => { cancelled = true; };
  }, []);

  const scanDuplicates = useCallback(async () => {
    setDupScanning(true);
    setDupMessage(null);
    try {
      const found = await invoke<DuplicateGroup[]>("servers_duplicates");
      setDuplicates(found ?? []);
      setDupMessage(found && found.length > 0 ? null : t("settings.duplicates.none"));
    } catch (error) {
      setDupMessage(actionMessage(error, t));
    } finally {
      setDupScanning(false);
    }
  }, [t]);

  const saveTmdbKey = useCallback(async () => {    setTmdbState("saving");
    try {
      await invoke("tmdb_key_set", { key: tmdbKey.trim() });
      setTmdbState("saved");
      // Posters already on screen were looked up with the old key.
      clearTmdbPosterCache();
      window.dispatchEvent(new Event("brushplayer:tmdb-key-changed"));
    } catch {
      setTmdbState("failed");
    }
  }, [tmdbKey]);

  const saveDanmakuCred = useCallback(async () => {
    setDanmakuState("saving");
    try {
      await invoke("danmaku_cred_set", {
        appId: danmakuAppId.trim(),
        appSecret: danmakuAppSecret.trim(),
      });
      setDanmakuState("saved");
    } catch {
      setDanmakuState("failed");
    }
  }, [danmakuAppId, danmakuAppSecret]);

  const saveMeta = useCallback(async (key: string, value: MetaOverride | null) => {
    if (value) await invoke("metadata_set", { key, meta: value });
    else await invoke("metadata_remove", { key });
    setMeta((current) => {
      const next = { ...current };
      if (value) next[key] = value;
      else delete next[key];
      return next;
    });
  }, []);

  const loadPath = useCallback((server: ServerSource, path: string) => {
    const token = ++browseToken.current;
    setLoading(true);
    setBrowseError(null);
    setLimit(120);
    const open = (target: ServerSource) =>
      invoke<MediaItem[]>("servers_browse", { serverId: target.id, path, fallbackBaseUrl: target.baseUrl })
        .then((loaded) => {
          if (browseToken.current !== token) return;
          setItems(loaded);
          setLoading(false);
          scrollRef.current?.scrollTo({ top: 0 });
        })
        .catch((error) => {
          if (browseToken.current !== token) return;
          setItems([]);
          setBrowseError(serverErrorMessage(error, t));
          setLoading(false);
        });
    const code = (error: unknown) => (error as { code?: string })?.code ?? "";
    void invoke<MediaItem[]>("servers_browse", { serverId: server.id, path, fallbackBaseUrl: server.baseUrl }).then(
      (loaded) => {
        if (browseToken.current !== token) return;
        setItems(loaded);
        setLoading(false);
        scrollRef.current?.scrollTo({ top: 0 });
      },
      async (error) => {
        if (code(error) === "unknownServer") {
          // The server was re-added under a new id: find it by its address and
          // retry once, then remember the fresh id.
          try {
            const list = await invoke<ServerSource[]>("servers_list");
            setServers(list);
            const replacement = list.find((entry) => entry.baseUrl === server.baseUrl);
            if (replacement && browseToken.current === token) {
              setActiveServer(replacement);
              saveStored(LAST_SERVER_KEY, replacement.id);
              if (!cancelledByReplacement(token)) await open(replacement);
              return;
            }
          } catch {
            // fall through to the message
          }
        }
        if (browseToken.current !== token) return;
        setItems([]);
        setBrowseError(serverErrorMessage(error, t));
        setLoading(false);
      },
    );
    function cancelledByReplacement(current: number) {
      return browseToken.current !== current;
    }
  }, [t]);

  const openServer = useCallback((server: ServerSource) => {
    setActiveServer(server);
    setCrumbs([{ path: "", name: server.name }]);
    setItems([]);
    setTab("browse");
    saveStored(LAST_SERVER_KEY, server.id);
    onWarmPlayer?.();
    loadPath(server, "");
  }, [loadPath, onWarmPlayer]);

  // Finishing a folder playback returns to that folder (home-origin playback
  // keeps returning to the home screen).
  useEffect(() => {
    if (libraryEpoch === 0 || !returnTarget) return;
    const server = servers.find((entry) => entry.id === returnTarget.serverId);
    if (!server) return;
    const segments = returnTarget.path.split("/").filter(Boolean);
    setActiveServer(server);
    setCrumbs([
      { path: "", name: server.name },
      ...segments.map((segment, index) => ({
        path: `/${segments.slice(0, index + 1).join("/")}`,
        name: decodeURIComponent(segment),
      })),
    ]);
    setTab("browse");
    loadPath(server, returnTarget.path);
  }, [libraryEpoch, returnTarget, servers, loadPath]);

  // Real playback for one file: a movie, or the single episode a details sheet
  // was opened for. Both the card click and the sheet's Play button end here —
  // the Play button used to call enterItem() again, which re-opened the very
  // same sheet, so a show folder holding a single episode could never start.
  const playMediaItem = useCallback((item: MediaItem) => {
    if (!activeServer) return;
    if (!isPlayable(item, activeServer.kind)) {
      setPlayError(t("library.not.playable"));
      return;
    }
    const key = `${activeServer.id}:${item.id}`;
    setPlayingKey(key);
    setPlayError(null);
    // Only the clicked show's own episodes may enter the queue: one folder
    // can hold several shows, and the playlist must not jump into another.
    const localSeason = seasonFolderNumber(crumbs[crumbs.length - 1]?.name ?? "");
    const localContext = seriesContextFor(crumbs.map((crumb) => crumb.name));
    const localGroups = groupSeriesList(
      items,
      localContext.title || crumbs[crumbs.length - 1]?.name || "",
      localSeason !== null ? localSeason : localContext.season,
    );
    const ownGroup = localGroups.find((group) =>
      group.episodes.some((entry) => entry.item.id === item.id));
    const videos = ownGroup
      ? ownGroup.episodes.map((entry) => entry.item)
      : sortMediaItems(
          items.filter((entry) => !entry.isDirectory && isVideoFile(entry.name) && !entry.name.startsWith(".")),
          "name",
          true,
        );
    const index = videos.findIndex((entry) => entry.id === item.id);
    const folderPath = crumbs[crumbs.length - 1]?.path ?? "";
    // A show keeps every episode in the playlist (jump back and forth); a
    // plain folder keeps the "rest of the folder" behaviour.
    const queue = ownGroup
      ? videos.map((entry) => entry.id).slice(0, 500)
      : index >= 0
        ? videos.slice(index + 1).map((entry) => entry.id).slice(0, 500)
        : [];
    void onPlayServer(
      activeServer,
      item,
      folderPath,
      queue,
      false,
      ownGroup && index >= 0 ? index : null,
      null,
      { serverId: activeServer.id, path: folderPath },
      activeServer.baseUrl,
    )
      .catch((error) => setPlayError(actionMessage(error, t)))
      .finally(() => setPlayingKey(null));
  }, [activeServer, crumbs, items, onPlayServer, t]);

  const enterItem = useCallback((item: MediaItem) => {
    if (!activeServer) return;
    if (!item.isDirectory) {
      // An episode (S01E01, 第3集, …) opens its details/cast first, even when
      // it is the only episode in the folder: clicking it must not behave like
      // clicking a movie. Its Play button calls playMediaItem directly.
      if (parseEpisodeNumber(item.name) !== null) {
        setDetailOpen({ item, contextName });
        return;
      }
      playMediaItem(item);
      return;
    }
    setCrumbs((current) => [...current, { path: item.id, name: item.name }]);
    onWarmPlayer?.();
    loadPath(activeServer, item.id);
  }, [activeServer, loadPath, onWarmPlayer, playMediaItem]);

  const goCrumb = useCallback((index: number) => {
    if (!activeServer) return;
    const crumb = crumbs[index];
    if (!crumb) return;
    setCrumbs(crumbs.slice(0, index + 1));
    loadPath(activeServer, crumb.path);
  }, [activeServer, crumbs, loadPath]);

  const back = useCallback(() => {
    if (!activeServer) return;
    if (crumbs.length > 1) goCrumb(crumbs.length - 2);
    else setTab("home");
  }, [activeServer, crumbs, goCrumb]);

  const playHistory = useCallback((entry: HistoryEntry) => {
    setPlayingKey(entry.path);
    setPlayError(null);
    void onPlayHistory(entry.path)
      .catch((error) => setPlayError(actionMessage(error, t)))
      .finally(() => setPlayingKey(null));
  }, [onPlayHistory, t]);

  const scanLibrary = useCallback(async (serverId?: string) => {
    const targets = servers.filter((server) => ["webdav", "smb", "local"].includes(server.kind) && (!serverId || server.id === serverId));
    if (targets.length === 0) return;
    setScanning(true);
    setScanError(null);
    try {
      for (const server of targets) {
        const found = await invoke<CatalogEntry[]>("library_scan", { serverId: server.id });
        setCatalog((current) => {
          // Replace rows for the selected server identity and its URL, even if
          // stale entries carry the previous UUID. Keep every other server.
          const normalize = (url: string) => url.trim().replace(/\/+$/, "").toLowerCase();
          const kept = current.filter((entry) =>
            entry.serverId !== server.id && normalize(entry.serverBaseUrl ?? "") !== normalize(server.baseUrl)
          );
          return dedupeCatalog([...kept, ...found]);
        });
      }
    } catch (error) {
      setScanError(actionMessage(error, t));
    } finally {
      setScanning(false);
    }
  }, [servers, t]);

  // First visit with an empty catalog: scan once in the background so the
  // home screen has shows/movies without the user hunting for a button.
  // Re-scan whenever the home page is opened after a couple of minutes, so
  // folders deleted on the server stop showing up on their own.
  const lastScan = useRef(0);
  useEffect(() => {
    if (tab !== "home" || scanning || servers.length === 0) return;
    if (Date.now() - lastScan.current < 120_000) return;
    lastScan.current = Date.now();
    void scanLibrary();
  }, [tab, scanning, servers, scanLibrary]);

  useEffect(() => {
    if (autoScanned.current || scanning || servers.length === 0 || catalog.length > 0) return;
    if (!servers.some((server) => ["webdav", "smb", "local"].includes(server.kind))) return;
    autoScanned.current = true;
    void scanLibrary();
  }, [servers, catalog, scanning, scanLibrary]);

  // History is stored per episode; the home strip shows one row per show and
  // opens the whole season/episode list, like Infuse.
  const recentPlays = useMemo(() => {
    const byShow = new Map<string, HistoryEntry>();
    for (const entry of history) {
      const file = readableFileName(entry.path);
      const episode = parseEpisodeNumber(file);
      const show = episode ? (showTitleFromFileName(file) || entry.title) : entry.title;
      const key = (show || entry.title).toLowerCase();
      const existing = byShow.get(key);
      if (!existing || entry.lastPlayedAt > existing.lastPlayedAt) byShow.set(key, entry);
    }
    return [...byShow.values()]
      .sort((left, right) => right.lastPlayedAt - left.lastPlayedAt)
      .slice(0, 12);
  }, [history]);

  // Resolve stale catalog IDs by URL, then partition posters by the currently
  // connected server. A removed server's rows must not appear under another
  // server just because the titles happen to match.
  const currentServerForEntry = useCallback((entry: CatalogEntry): ServerSource | null => {
    const normalizeUrl = (url: string) => url.trim().replace(/\/+$/, "").toLowerCase();
    return servers.find((server) => server.id === entry.serverId)
      ?? servers.find((server) => normalizeUrl(server.baseUrl) === normalizeUrl(entry.serverBaseUrl ?? ""))
      ?? null;
  }, [servers]);

  // Drop catalog rows whose server was deleted; map valid rows onto the current
  // server object (new IDs after re-add are resolved by base URL).
  const validCatalog = useMemo(() => catalog.flatMap((entry) => {
    const server = currentServerForEntry(entry);
    return server ? [{ entry, server }] : [];
  }), [catalog, currentServerForEntry]);

  // One card per show/movie *within the same server* even if a rescan left
  // duplicates behind. Different servers are never merged into one poster.
  const uniqueByTitle = useCallback((entries: CatalogEntry[]) => {
    const seen = new Map<string, CatalogEntry>();
    const seenItem = new Set<string>();
    const ordered = [...entries].sort((left, right) => right.episodes - left.episodes);
    for (const entry of ordered) {
      const title = titleKey(entry.title);
      if (!title) continue;
      // Resolve the current server identity so stale IDs for the same URL
      // collapse together, while different server URLs remain separate.
      const server = currentServerForEntry(entry);
      // Prefer the current server ID when a row's stored ID is stale. This
      // collapses an old ID and the current ID for the same server URL.
      const serverKey = server?.id ?? ((entry.serverBaseUrl ?? "").trim().replace(/\/+$/, "").toLowerCase() || entry.serverId || "unknown-server");
      const key = `${serverKey}|${title}`;
      const itemKey = `${serverKey}|${entry.itemId ?? ""}`;
      if (seenItem.has(itemKey)) continue;
      const existing = seen.get(key);
      if (!existing) {
        seenItem.add(itemKey);
        seen.set(key, entry);
        continue;
      }
      seenItem.add(itemKey);
      seen.set(key, {
        ...existing,
        episodes: Math.max(existing.episodes, entry.episodes),
        seasons: Math.max(existing.seasons, entry.seasons),
        // Never drop a film's instalment list: whichever row carries it wins.
        parts: (existing.parts?.length ?? 0) >= (entry.parts?.length ?? 0)
          ? existing.parts
          : entry.parts,
      });
    }
    return [...seen.values()].sort((left, right) => naturalCompare(left.title, right.title));
  }, [currentServerForEntry]);

  // Each connected server gets its own inline poster group on the home page.
  // This keeps credentials and item IDs scoped to the source that produced them.
  const homeServerSections = useMemo(() => servers.map((server) => {
    const entries = validCatalog.filter((row) => row.server.id === server.id).map((row) => row.entry);
    return {
      server,
      shows: uniqueByTitle(entries.filter((entry) => entry.kind === "show" && !entry.unmatched)),
      movies: uniqueByTitle(entries.filter((entry) => entry.kind === "movie" && !entry.unmatched)),
    };
  }), [servers, validCatalog, uniqueByTitle]);

  const focusServerPosters = useCallback((serverId: string) => {
    setTab("home");
    window.setTimeout(() => {
      document.getElementById(`server-posters-${serverId}`)?.scrollIntoView({ behavior: "smooth", block: "start" });
    }, 0);
  }, []);

  const homeShows = useMemo(
    () => homeServerSections.flatMap((section) => section.shows),
    [homeServerSections],
  );
  // A film keeps its own card even when a series shares its title; server
  // sections remain distinct above.
  const homeMovies = useMemo(
    () => homeServerSections.flatMap((section) => section.movies),
    [homeServerSections],
  );

  const playableCatalogEntry = useCallback((entry: CatalogEntry): CatalogEntry => {
    const server = currentServerForEntry(entry);
    return server ? { ...entry, serverId: server.id, serverBaseUrl: server.baseUrl } : entry;
  }, [currentServerForEntry]);

  // ---- Search ----------------------------------------------------------
  // Two layers, both instant:
  //  1. the scanned catalog (shows/movies) — this is what makes typing feel
  //     immediate, and it is the only thing that can find a show whose folder
  //     the user is not currently looking at;
  //  2. a deep walk of the server (bounded) run only when the catalog has no
  //     answer, so a loose file buried in a release folder is still findable.
  const catalogMatches = useMemo(() => {
    const needle = titleKey(query);
    if (!needle) return [];
    return [...homeShows, ...homeMovies].filter((entry) =>
      titleKey(entry.title).includes(needle)
      || titleKey(entry.itemName ?? "").includes(needle)
    );
  }, [query, homeShows, homeMovies]);

  const folderMatches = useMemo(() => {
    const needle = titleKey(query);
    if (!needle) return [];
    return items.filter((item) => titleKey(item.name).includes(needle));
  }, [query, items]);

  const deepSearch = useCallback(async (term: string) => {
    const targets = servers.filter((server) => server.kind === "webdav");
    if (targets.length === 0 || !term.trim()) {
      setSearchResults([]);
      return;
    }
    setSearching(true);
    try {
      const found = await invoke<MediaItem[]>("servers_search", { query: term.trim() });
      setSearchResults(dedupeMedia(found ?? []));
    } catch {
      setSearchResults([]);
    } finally {
      setSearching(false);
    }
  }, [servers]);

  // Reset results when the term is cleared, so the search tab never keeps a
  // stale list from a previous query.
  useEffect(() => {
    if (!query.trim()) {
      setSearchResults(null);
      setSearching(false);
    }
  }, [query]);

  const submitSearch = useCallback(() => {
    const term = query.trim();
    if (!term) return;
    setTab("search");
    void deepSearch(term);
  }, [query, deepSearch]);

  // A catalog row stores the server id it was scanned under. Removing and
  // re-adding a server mints a new id, so an old row would otherwise report
  // "this server is no longer configured" even though the media is reachable.
  // Match by id, then by base URL, then accept the only configured server.
  const serverForCatalogEntry = useCallback((entry: CatalogEntry): ServerSource | null => {
    const normalizeUrl = (url: string) => url.toLowerCase().replace(/\/+$/, "");
    const entryUrl = normalizeUrl(entry.serverBaseUrl ?? "");
    const byId = servers.find((value) => value.id === entry.serverId);
    if (byId) return byId;
    if (entryUrl) {
      const byUrl = servers.find((value) => normalizeUrl(value.baseUrl) === entryUrl);
      if (byUrl) return byUrl;
    }
    if (servers.length === 1) return servers[0];
    return null;
  }, [servers]);

  const playCatalogEntry = useCallback((entry: CatalogEntry, part?: CatalogPart) => {
    const server = serverForCatalogEntry(entry);
    if (!server) {
      void invoke("ui_log", {
        message: `play blocked: no server for entry ${entry.title} (id=${entry.serverId} url=${entry.serverBaseUrl}, servers=${servers.length})`,
      }).catch(() => {});
      setPlayError(t("servers.error.unknownServer"));
      return;
    }
    // A film with sequels plays the instalment that was picked, not part 1.
    const itemId = part?.itemId ?? entry.itemId;
    const itemName = part?.itemName ?? entry.itemName;
    setActiveServer(server);
    setCrumbs([{ path: "", name: server.name }, { path: entry.path, name: entry.title }]);
    // Home-origin playback returns to the home screen, so the tab stays.
    setPlayingKey(`${entry.serverId}:${itemId}`);
    setPlayError(null);
    const item: MediaItem = {
      id: itemId,
      name: itemName,
      isDirectory: false,
      size: 0,
      modifiedAt: null,
      mediaType: null,
    };
    // The other instalments stay in the playlist, so part 1 rolls into part 2.
    const queue = (entry.parts ?? []).map((value) => value.itemId);
    const startIndex = part && queue.length > 1 ? Math.max(0, queue.indexOf(itemId)) : null;
    void onPlayServer(server, item, entry.path, queue, false, startIndex, null, null, server.baseUrl)
      .catch((error) => setPlayError(actionMessage(error, t)))
      .finally(() => setPlayingKey(null));
  }, [serverForCatalogEntry, servers.length, onPlayServer, t]);

  // A film with more than one instalment opens a sheet to pick which one; a
  // single film plays straight away, exactly as before.
  const openCatalogMovie = useCallback((entry: CatalogEntry) => {
    const parts = entry.parts ?? [];
    if (parts.length > 1) {
      setMovieParts({ entry, parts });
      return;
    }
    playCatalogEntry(entry);
  }, [playCatalogEntry]);

  const openCatalogShow = useCallback(async (entry: CatalogEntry) => {
    setShowPreview({ entry, group: null, loading: true });
    setPlayError(null);
    // Use the server this entry actually resolves to now, not the id it was
    // scanned under: a re-added server changed its id, and browsing with the
    // stale one left the sheet spinning forever.
    const resolved = serverForCatalogEntry(entry);
    const browseServerId = resolved?.id ?? entry.serverId;
    const browseBaseUrl = resolved?.baseUrl ?? entry.serverBaseUrl;
    try {
      const items = await invoke<MediaItem[]>("servers_browse", {
        serverId: browseServerId,
        path: entry.path,
        fallbackBaseUrl: browseBaseUrl,
      });
      const folder = entry.path.split("/").filter(Boolean).pop() ?? "";
      // Build the list straight from the folder: a one-episode folder still
      // opens as a show, and the title match cannot drop the whole list.
      const own = episodesForShow(items, entry.title, seasonFolderNumber(folder));
      const groups: SeriesGroup[] = own ? [own] : [];

      // A merged show lives in s01/, s02/, ...: pull the sibling season
      // folders so the sheet can switch seasons from the home card.
      const parent = entry.path.replace(/\/[^/]+$/, "");
      if (parent && parent !== entry.path && groups.length > 0) {
        try {
          const siblings = await invoke<MediaItem[]>("servers_browse", {
            serverId: browseServerId,
            path: parent,
            fallbackBaseUrl: browseBaseUrl,
          });
          const seasonFolders = siblings
            .filter((item) => item.isDirectory && seasonFolderNumber(item.name) !== null && item.id !== entry.path)
            .slice(0, 12);
          for (const sibling of seasonFolders) {
            const sub = await invoke<MediaItem[]>("servers_browse", {
              serverId: browseServerId,
              path: sibling.id,
              fallbackBaseUrl: browseBaseUrl,
            });
            const extra = episodesForShow(sub, entry.title, seasonFolderNumber(sibling.name));
            if (extra) groups.push(extra);
          }
        } catch {
          // Parent not readable: keep what we have.
        }
      }

      if (groups.length === 0) {
        setShowPreview(null);
        setPlayError(t("library.show.empty"));
        return;
      }

      const episodes = groups.flatMap((candidate) => candidate.episodes);
      episodes.sort((left, right) =>
        left.season - right.season
        || left.episode - right.episode
        || naturalCompare(left.item.name, right.item.name));
      const group = episodes.length > 0
        ? {
            title: entry.title,
            seasons: [...new Set(episodes.map((episode) => episode.season))].sort((a, b) => a - b),
            episodes,
          }
        : null;
      setShowPreview({ entry, group, loading: false });
      if (!group) setPlayError(t("library.show.empty"));
    } catch (error) {
      setShowPreview(null);
      setPlayError(actionMessage(error, t));
    }
  }, [serverForCatalogEntry, loadPath, t]);

  // Resuming from history should behave like opening the show: every episode
  // of that show in the playlist, starting where the user stopped.
  const resumeHistory = useCallback(async (entry: HistoryEntry) => {
    const file = readableFileName(entry.path);
    const episode = parseEpisodeNumber(file);
    if (!episode) {
      playHistory(entry);
      return;
    }
    const title = (showTitleFromFileName(file) || entry.title).trim().toLowerCase();
    const show = catalog.find(
      (candidate) => candidate.kind === "show" && candidate.title.trim().toLowerCase() === title,
    );
    if (!show) {
      playHistory(entry);
      return;
    }
    const server = servers.find((value) => value.id === show.serverId)
      ?? servers.find((value) => value.baseUrl === show.serverBaseUrl);
    if (!server) {
      playHistory(entry);
      return;
    }
    try {
      const items = await invoke<MediaItem[]>("servers_browse", {
        serverId: server.id,
        path: show.path,
        fallbackBaseUrl: server.baseUrl,
      });
      const folder = show.path.split("/").filter(Boolean).pop() ?? "";
      const group = episodesForShow(items, show.title, seasonFolderNumber(folder));
      if (!group) {
        playHistory(entry);
        return;
      }
      let index = group.episodes.findIndex((candidate) => candidate.item.name === file);
      if (index < 0) {
        index = group.episodes.findIndex(
          (candidate) => candidate.season === episode.season && candidate.episode === episode.episode,
        );
      }
      if (index < 0) {
        playHistory(entry);
        return;
      }
      setActiveServer(server);
      setCrumbs([{ path: "", name: server.name }, { path: show.path, name: show.title }]);
      void onPlayServer(
        server,
        group.episodes[index].item,
        show.path,
        group.episodes.map((candidate) => candidate.item.id),
        false,
        index,
        entry.position,
        null,
        server.baseUrl,
      );
    } catch {
      playHistory(entry);
    }
  }, [catalog, servers, onPlayServer, playHistory, loadPath, t]);

  // Watched position of one episode, matched by file name because history keys
  // store the full playback URL while a catalog item carries only its name.
  const progressForItem = useCallback((item: MediaItem) => {
    const name = item.name.toLowerCase();
    const hit = history.find((entry) => {
      const file = readableFileName(entry.path).toLowerCase();
      return file === name;
    });
    if (!hit || hit.duration <= 0) return null;
    return { position: hit.position, duration: hit.duration };
  }, [history]);

  const playPreviewEpisode = useCallback((item: MediaItem, queue: string[], startIndex: number | null = null) => {
    const entry = showPreview?.entry;
    if (!entry) return;
    // Catalog rows can outlive a server's id (for example after the saved
    // server was re-added). Opening the poster already resolves by id, URL, or
    // the only configured server; episode playback must use that same fallback
    // instead of silently returning when the old id no longer exists.
    const server = serverForCatalogEntry(entry);
    if (!server) {
      setShowPreview(null);
      setPlayError(t("servers.error.unknownServer"));
      return;
    }
    setShowPreview(null);
    setActiveServer(server);
    setCrumbs([{ path: "", name: server.name }, { path: entry.path, name: entry.title }]);
    setPlayingKey(`${server.id}:${item.id}`);
    setPlayError(null);
    void onPlayServer(
      server,
      item,
      entry.path,
      queue,
      false,
      startIndex,
      null,
      null,
      server.baseUrl,
    )
      .catch((error) => setPlayError(actionMessage(error, t)))
      .finally(() => setPlayingKey(null));
  }, [showPreview, serverForCatalogEntry, onPlayServer, t]);

  const playSeriesEpisode = useCallback((item: MediaItem, queue: string[], startIndex: number | null = null) => {
    if (!activeServer) return;
    setSeriesOpen(null);
    setPlayingKey(`${activeServer.id}:${item.id}`);
    setPlayError(null);
    const folderPath = crumbs[crumbs.length - 1]?.path ?? "";
    void onPlayServer(activeServer, item, folderPath, queue, false, startIndex, null, {
      serverId: activeServer.id,
      path: folderPath,
    }, activeServer.baseUrl)
      .catch((error) => setPlayError(actionMessage(error, t)))
      .finally(() => setPlayingKey(null));
  }, [activeServer, crumbs, onPlayServer, t]);

  const removeHistory = useCallback((path: string) => {
    void invoke("history_remove", { path })
      .then(() => setHistory((list) => list.filter((entry) => entry.path !== path)))
      .catch((error) => setHistoryError(serverErrorMessage(error, t)));
  }, [t]);

  const clearHistory = useCallback(() => {
    if (!window.confirm(t("history.clear.confirm"))) return;
    void invoke("history_clear")
      .then(() => setHistory([]))
      .catch((error) => setHistoryError(serverErrorMessage(error, t)));
  }, [t]);

  const removeServer = useCallback((server: ServerSource) => {
    if (!window.confirm(`${t("server.remove.confirm")} ${server.name}?`)) return;
    void invoke("servers_remove", { serverId: server.id })
      .then(() => {
        setServers((list) => list.filter((entry) => entry.id !== server.id));
        if (activeServer?.id === server.id) {
          setActiveServer(null);
          setTab("home");
        }
      })
      .catch((error) => setServersError(serverErrorMessage(error, t)));
  }, [activeServer, t]);

  const currentPath = crumbs[crumbs.length - 1]?.path ?? "";
  const visibleItems = useMemo(() => {
    const filtered = items.filter((item) => {
      if (item.isDirectory) return true;
      if (showAll) return true;
      return isVideoFile(item.name) || isSubtitleFile(item.name);
    });
    return sortMediaItems(filtered, sortMode, sortAscending);
  }, [items, showAll, sortMode, sortAscending]);

  const folderName = crumbs[crumbs.length - 1]?.name ?? "";
  // A show is identified by its own folder, never by the bare "s01" season
  // folder below it: 绝命毒师/s01/... must be looked up as 绝命毒师, otherwise
  // TMDB answers with an unrelated show.
  const seriesContext = useMemo(
    () => seriesContextFor(crumbs.map((crumb) => crumb.name)),
    [crumbs],
  );
  const folderSeason = useMemo(() => {
    const own = seasonFolderNumber(folderName);
    return own !== null ? own : seriesContext.season;
  }, [folderName, seriesContext]);
  // Cards and the detail sheet both search TMDB with the show name.
  const contextName = seriesContext.title || folderName;
  // Grouping follows the filenames, so one folder may hold several shows and
  // each one keeps its own poster instead of one folder-wide guess.
  const seriesGroups = useMemo(
    () => groupSeriesList(items, seriesContext.title || folderName, folderSeason),
    [items, seriesContext.title, folderName, folderSeason],
  );
  const seriesIds = useMemo(
    () => new Set(seriesGroups.flatMap((group) => group.episodes.map((entry) => entry.item.id))),
    [seriesGroups],
  );
  const displayItems = seriesGroups.length > 0
    ? visibleItems.filter((item) => !seriesIds.has(item.id))
    : visibleItems;
  const gridItems = displayItems.filter((item) => item.isDirectory || isVideoFile(item.name));
  const shownItems = displayItems.slice(0, limit);
  const shownGridItems = gridItems.slice(0, limit);
  const continueWatching = useMemo(
    () => history.filter((entry) => historyProgress(entry) > 0 && !isCompleted(entry)).slice(0, 12),
    [history],
  );

  const coverPathFor = useCallback((item: MediaItem) => {
    if (item.isDirectory || !isVideoFile(item.name)) return null;
    return coverCandidateFor(item.name, items)?.id ?? null;
  }, [items]);

  const favoriteFor = useCallback((item: MediaItem) => {
    if (!activeServer) return null;
    return favorites.find(
      (entry) => entry.serverId === activeServer.id && entry.path === item.id,
    ) ?? null;
  }, [activeServer, favorites]);

  const toggleFavorite = useCallback(async (item: MediaItem) => {
    if (!activeServer) return;
    const existing = favoriteFor(item);
    try {
      if (existing) {
        await invoke("favorites_remove", { id: existing.id });
        setFavorites((list) => list.filter((entry) => entry.id !== existing.id));
      } else {
        const created = await invoke<Favorite>("favorites_add", {
          serverId: activeServer.id,
          serverName: activeServer.name,
          path: item.id,
          name: item.name,
          trail: [...crumbs, { path: item.id, name: item.name }],
        });
        setFavorites((list) => [...list, created]);
      }
    } catch (error) {
      setPlayError(actionMessage(error, t));
    }
  }, [activeServer, crumbs, favoriteFor, t]);

  const openFavorite = useCallback((favorite: Favorite) => {
    const server = servers.find((entry) => entry.id === favorite.serverId);
    if (!server) return;
    setActiveServer(server);
    setCrumbs(favorite.trail.length > 1
      ? favorite.trail
      : [{ path: "", name: server.name }, { path: favorite.path, name: favorite.name }]);
    setTab("browse");
    loadPath(server, favorite.path);
  }, [servers, loadPath]);

  const openAddForm = () => setFormOpen({ editing: null });
  const addLocalFolder = async () => {
    try {
      const server = await invoke<ServerSource | null>("servers_pick_local_folder");
      if (server) onSaved(server);
    } catch (error) {
      setServersError(actionMessage(error, t));
    }
  };
  const openLocalFile = async () => {
    try {
      const path = await invoke<string | null>("servers_open_local_file");
      if (path) await onPlayHistory(path);
    } catch (error) {
      setPlayError(actionMessage(error, t));
    }
  };
  const openEditForm = (server: ServerSource) => setFormOpen({ editing: server });
  const onSaved = (server: ServerSource) => {
    setFormOpen(null);
    refreshServers();
    openServer(server);
  };

  const videoCount = visibleItems.filter((item) => !item.isDirectory && isVideoFile(item.name)).length;
  const folderCount = visibleItems.filter((item) => item.isDirectory).length;

  return (
    <div className="lib-root">
      <header className="lib-topbar">
        <button
          type="button"
          className="lib-brand"
          onClick={() => {
            setTab("home");
            setSeriesOpen(null);
            setDetailOpen(null);
          }}
          title={t("library.home")}
        >
          <img className="lib-brand-logo" src={logoUrl} alt="" aria-hidden="true" />
          <span className="lib-brand-name">Infuse</span>
        </button>
        <nav className="lib-tabs" aria-label="Library">
          {(["home", "servers", "history", "settings"] as const).map((value) => (
            <button
              key={value}
              type="button"
              className={`lib-tab ${tab === value ? "active" : ""}`}
              onClick={() => {
                setTab(value);
                if (value === "history") refreshHistory();
                if (value === "servers") refreshServers();
              }}
            >
              {t(`library.tab.${value}`)}
            </button>
          ))}
        </nav>
        <div className="lib-top-actions">
          <form
            className="lib-search"
            onSubmit={(event) => { event.preventDefault(); submitSearch(); }}
            role="search"
          >
            <input
              className="lib-search-input"
              type="search"
              value={query}
              placeholder={t("library.search.placeholder")}
              aria-label={t("library.search")}
              spellCheck={false}
              onChange={(event) => setQuery(event.target.value)}
              onKeyDown={(event) => {
                if (event.key === "Escape") { setQuery(""); setSearchResults(null); }
              }}
            />
            <button type="submit" className="lib-search-go" title={t("library.search")}>
              <svg viewBox="0 0 24 24" aria-hidden="true">
                <circle cx="11" cy="11" r="6" fill="none" stroke="currentColor" strokeWidth="2" />
                <path d="M15.5 15.5 L20 20" stroke="currentColor" strokeWidth="2" strokeLinecap="round" />
              </svg>
            </button>
          </form>
          {playerActive && (
            <button type="button" className="lib-button ghost" onClick={onShowPlayer}>
              {t("library.player")}
            </button>
          )}
          <button type="button" className="lib-button accent" onClick={openAddForm}>
            <span aria-hidden="true">+</span> {t("server.add")}
          </button>
          <button type="button" className="lib-button ghost" onClick={() => void addLocalFolder()}>{t("server.local.add")}</button>
          <button type="button" className="lib-button ghost" onClick={() => void openLocalFile()}>{t("server.local.file")}</button>
        </div>
      </header>

      <div className="lib-scroll" ref={scrollRef} onMouseEnter={onWarmPlayer}>
        {tab === "home" && (
          <main className="lib-page">
            <section className="lib-section lib-section-first">
              <div className="lib-section-head">
                <h2>{t("panel.history")}</h2>
                <div className="lib-section-actions">
                  <button type="button" className="lib-link" onClick={() => setTab("history")}>
                    {t("library.view.all")}
                  </button>
                </div>
              </div>
              {scanError && <div className="lib-error" role="alert"><span>{scanError}</span></div>}
              {recentPlays.length === 0 ? (
                <div className="lib-empty-card small">
                  <h3>{t("library.history.empty")}</h3>
                  <p>{t("library.empty.hint")}</p>
                  {servers[0] && (
                    <button type="button" className="lib-button accent" onClick={() => openServer(servers[0])}>
                      {t("library.browse")}
                    </button>
                  )}
                </div>
              ) : (
                <div className="lib-hrow">
                  {recentPlays.map((entry) => {
                    const progress = historyProgress(entry);
                    const fileName = readableFileName(entry.path);
                    const episode = parseEpisodeNumber(fileName);
                    return (
                      <button
                        key={entry.path}
                        type="button"
                        className="lib-continue-card"
                        onMouseEnter={() => preloadPath(entry.path)}
                        onClick={() => void resumeHistory(entry)}
                        title={entry.title}
                      >
                        <Poster name={entry.title} kind="video" progress={progress} />
                        <span className="lib-card-title">
                          {episode ? showTitleFromFileName(fileName) || entry.title : entry.title}
                        </span>
                        <span className="lib-card-meta">
                          {formatHistorySubtitle(entry, Math.floor(Date.now() / 1000))}
                        </span>
                        {playingKey === entry.path && <span className="lib-card-busy">…</span>}
                      </button>
                    );
                  })}
                </div>
              )}
            </section>

            <div className="lib-home-split">
            <section className="lib-section">
              <div className="lib-section-head">
                <h2>{t("library.servers")}</h2>
                <button type="button" className="lib-link" onClick={() => setTab("servers")}>{t("library.view.all")}</button>
              </div>
              {servers.length === 0 ? (
                <div className="lib-empty-card">
                  <span className="lib-empty-icon">◈</span>
                  <h3>{t("library.empty.title")}</h3>
                  <p>{t("library.empty.hint")}</p>
                  <button type="button" className="lib-button accent" onClick={openAddForm}>{t("server.add.first")}</button>
                </div>
              ) : (
                <div className="lib-server-grid">
                  {servers.map((server) => {
                    const posters = homeServerSections.find((section) => section.server.id === server.id);
                    return (
                      <div key={server.id} className="lib-server-card">
                        <button
                          type="button"
                          className="lib-server-main"
                          onClick={() => focusServerPosters(server.id)}
                        >
                          <span className="lib-server-mark">{initials(server.name)}</span>
                          <span className="lib-server-text">
                            <strong>{server.name}</strong>
                            <small>{server.baseUrl}</small>
                            {posters && <small>{posters.shows.length} {t("library.shows")} · {posters.movies.length} {t("library.movies")}</small>}
                          </span>
                        </button>
                        <div className="lib-server-actions">
                          <button type="button" className="lib-icon-button" onClick={() => openServer(server)} title={t("library.browse")}>▶</button>
                          <button type="button" className="lib-icon-button" onClick={() => openEditForm(server)} title={t("server.edit")}>✎</button>
                          <button type="button" className="lib-icon-button danger" onClick={() => removeServer(server)} title={t("server.remove")}>×</button>
                        </div>
                      </div>
                    );
                  })}
                </div>
              )}
            </section>

            <section className="lib-section">
              <div className="lib-section-head">
                <h2>{t("favorites.title")}</h2>
                <span className="lib-section-count">{favorites.length}</span>
              </div>
              {favorites.length === 0 ? (
                <div className="lib-empty-card small">
                  <p>{t("favorites.empty")}</p>
                </div>
              ) : (
                <div className="lib-fav-list">
                  {favorites.map((favorite) => (
                    <button
                      key={favorite.id}
                      type="button"
                      className="lib-fav-row"
                      onClick={() => openFavorite(favorite)}
                      onContextMenu={(event) => {
                        event.preventDefault();
                        setFavMenu({ x: event.clientX, y: event.clientY, favorite });
                      }}
                      title={favorite.name}
                    >
                      <span className="lib-fav-icon" aria-hidden="true">
                        <svg viewBox="0 0 24 24">
                          <path d="M3.5 6.5 A1.5 1.5 0 0 1 5 5 H9.5 L11.5 7.5 H19 A1.5 1.5 0 0 1 20.5 9 V17.5 A1.5 1.5 0 0 1 19 19 H5 A1.5 1.5 0 0 1 3.5 17.5 Z" fill="currentColor" />
                        </svg>
                      </span>
                      <span className="lib-fav-copy">
                        <strong>{favorite.name}</strong>
                        <small>{favorite.serverName}</small>
                      </span>
                      <span className="lib-row-arrow">›</span>
                    </button>
                  ))}
                </div>
              )}
            </section>
            </div>

            {homeServerSections.map(({ server, shows, movies }) => (
              <section id={`server-posters-${server.id}`} key={server.id} className="lib-section lib-server-poster-group">
                <div className="lib-server-group-heading">
                  <span className="lib-server-group-mark">{initials(server.name)}</span>
                  <div className="lib-server-group-copy">
                    <h2>{server.name}</h2>
                    <span>{server.baseUrl}</span>
                  </div>
                  <span className="lib-server-group-count">{shows.length + movies.length} 部影片</span>
                  <button type="button" className="lib-link" disabled={scanning} onClick={() => void scanLibrary(server.id)}>
                    {scanning ? t("library.scanning") : t("library.rescan")}
                  </button>
                </div>
                {shows.length > 0 && (
                  <>
                    <div className="lib-server-media-head">
                      <h3>{t("library.shows")}</h3>
                      <span>{shows.length}</span>
                    </div>
                    <div className="lib-catalog-grid">
                      {shows.map((entry) => {
                        const key = seriesMetaKey(server.id, entry.path, entry.title);
                        const override = meta[key] ?? null;
                        return (
                          <button
                            key={`${server.id}:${entry.path}:${entry.itemId}`}
                            type="button"
                            className="lib-continue-card lib-catalog-card"
                            onClick={() => void openCatalogShow(playableCatalogEntry(entry))}
                            title={override?.title || entry.title}
                          >
                            <Poster name={entry.title} kind="series" tmdbDirectory overridePoster={override?.poster ?? null} />
                            <span className="lib-card-edit" role="button" tabIndex={0} title={t("metadata.edit")} onClick={(event) => {
                              event.stopPropagation();
                              setEditTarget({ key, title: override?.title || entry.title, override });
                            }}>✎</span>
                            <span className="lib-card-title">{override?.title || entry.title}</span>
                            <span className="lib-card-meta">{entry.seasons} {t("library.seasons")} · {entry.episodes} {t("library.episodes")}</span>
                          </button>
                        );
                      })}
                    </div>
                  </>
                )}
                {movies.length > 0 && (
                  <>
                    <div className="lib-server-media-head">
                      <h3>{t("library.movies")}</h3>
                      <span>{movies.length}</span>
                    </div>
                    <div className="lib-catalog-grid">
                      {movies.map((entry) => {
                        const key = itemMetaKey(server.id, entry.itemId);
                        const override = meta[key] ?? null;
                        const playable = { ...entry, serverId: server.id, serverBaseUrl: server.baseUrl };
                        return (
                          <button
                            key={`${server.id}:${entry.path}:${entry.itemId}`}
                            type="button"
                            className="lib-continue-card lib-catalog-card"
                            onClick={() => openCatalogMovie(playable)}
                            title={override?.title || entry.title}
                          >
                            <Poster name={entry.title} kind="video" contextName={entry.year ?? ""} overridePoster={override?.poster ?? null} />
                            <span className="lib-card-info" role="button" tabIndex={0} title={t("library.info")} onClick={(event) => {
                              event.stopPropagation();
                              setDetailEntry(playable);
                            }}>i</span>
                            <span className="lib-card-edit" role="button" tabIndex={0} title={t("metadata.edit")} onClick={(event) => {
                              event.stopPropagation();
                              setEditTarget({ key, title: override?.title || entry.title, override });
                            }}>✎</span>
                            <span className="lib-card-title">{override?.title || entry.title}</span>
                            <span className="lib-card-meta">{entry.parts && entry.parts.length > 1
                              ? `${entry.parts.length} ${t("library.parts")}${entry.year ? ` · ${entry.year}` : ""}`
                              : (entry.year ?? t("library.kind.video"))}</span>
                            {playingKey === `${server.id}:${entry.itemId}` && <span className="lib-card-busy">…</span>}
                          </button>
                        );
                      })}
                    </div>
                  </>
                )}
                {shows.length === 0 && movies.length === 0 && (
                  <p className="lib-muted">{t("library.empty.hint")}</p>
                )}
              </section>
            ))}
          </main>
        )}

        {tab === "servers" && (
          <main className="lib-page">
            <div className="lib-page-head">
              <div>
                <span className="lib-eyebrow">WEBDAV</span>
                <h1>{t("library.servers")}</h1>
              </div>
              <div className="lib-page-actions">
                <button type="button" className="lib-button ghost" onClick={() => void addLocalFolder()}>{t("server.local.add")}</button>
                <button type="button" className="lib-button ghost" onClick={() => void openLocalFile()}>{t("server.local.file")}</button>
                <button type="button" className="lib-button accent" onClick={openAddForm}>+ {t("server.add")}</button>
              </div>
            </div>
            {serversError && <div className="lib-error" role="alert">{serversError}</div>}
            {servers.length === 0 ? (
              <div className="lib-empty-card">
                <h3>{t("library.empty.title")}</h3>
                <p>{t("library.empty.hint")}</p>
                <button type="button" className="lib-button accent" onClick={openAddForm}>{t("server.add.first")}</button>
              </div>
            ) : (
              <div className="lib-server-grid wide">
                {servers.map((server) => (
                  <div key={server.id} className="lib-server-card">
                    <button type="button" className="lib-server-main" onClick={() => focusServerPosters(server.id)}>
                      <span className="lib-server-mark">{initials(server.name)}</span>
                      <span className="lib-server-text">
                        <strong>{server.name}</strong>
                        <small>{server.baseUrl}</small>
                      </span>
                    </button>
                    <div className="lib-server-actions">
                      {server.kind !== "local" && <button type="button" className="lib-icon-button" onClick={() => openEditForm(server)} title={t("server.edit")}>✎</button>}
                      <button type="button" className="lib-icon-button danger" onClick={() => removeServer(server)} title={t("server.remove")}>×</button>
                    </div>
                  </div>
                ))}
              </div>
            )}
          </main>
        )}

        {tab === "browse" && activeServer && (
          <main className="lib-page browse">
            <div className="lib-browse-head">
              <button type="button" className="lib-round-button" onClick={back} title={t("browser.back")}>‹</button>
              <div className="lib-breadcrumbs">
                {crumbs.map((crumb, index) => (
                  <span key={`${crumb.path}-${index}`} className="lib-crumb-wrap">
                    {index > 0 && <span className="lib-crumb-sep">/</span>}
                    <button
                      type="button"
                      className={`lib-crumb ${index === crumbs.length - 1 ? "current" : ""}`}
                      onClick={() => goCrumb(index)}
                    >
                      {crumb.name}
                    </button>
                  </span>
                ))}
              </div>
              <div className="lib-browse-actions">
                <button type="button" className="lib-round-button" onClick={() => loadPath(activeServer, currentPath)} title={t("library.refresh")}>↻</button>
                <button
                  type="button"
                  className="lib-round-button"
                  onClick={() => {
                    const current: MediaItem = {
                      id: currentPath,
                      name: folderName || activeServer.name,
                      isDirectory: true,
                      size: 0,
                      modifiedAt: null,
                      mediaType: null,
                    };
                    void toggleFavorite(current);
                  }}
                  title={favoriteFor({ id: currentPath, name: folderName } as MediaItem)
                    ? t("favorites.remove")
                    : t("favorites.add")}
                >
                  {favoriteFor({ id: currentPath, name: folderName } as MediaItem) ? "★" : "☆"}
                </button>
                <label
                  className={`lib-switch ${posterMode ? "active" : ""}`}
                  title={posterMode ? t("library.posters.on") : t("library.posters.off")}
                >
                  <input
                    type="checkbox"
                    checked={posterMode}
                    onChange={(event) => setPosterMode(event.target.checked)}
                  />
                  <span className="lib-switch-track" aria-hidden="true"><span className="lib-switch-knob" /></span>
                  <span className="lib-switch-text">{t("library.posters")}</span>
                </label>
                {posterMode && (
                  <div className="lib-segmented" role="group" aria-label={t("library.view")}>
                    <button type="button" className={viewMode === "grid" ? "active" : ""} onClick={() => setViewMode("grid")} title={t("library.grid")}>▦</button>
                    <button type="button" className={viewMode === "list" ? "active" : ""} onClick={() => setViewMode("list")} title={t("library.list")}>☰</button>
                  </div>
                )}
                <select
                  className="lib-select"
                  value={sortMode}
                  onChange={(event) => {
                  const next = event.target.value as MediaSortMode;
                  setSortMode(next);
                  // Dates are most useful newest-first; names read A to Z.
                  setSortAscending(next !== "modified");
                }}
                  aria-label={t("browser.sort")}
                >
                  <option value="name">{t("browser.sort.name")}</option>
                  <option value="modified">{t("browser.sort.modified")}</option>
                  <option value="size">{t("browser.sort.size")}</option>
                </select>
                <button type="button" className="lib-round-button" onClick={() => setSortAscending((value) => !value)} title="⇅">
                  {sortAscending ? "↑" : "↓"}
                </button>
                <label className="lib-check">
                  <input type="checkbox" checked={showAll} onChange={(event) => setShowAll(event.target.checked)} />
                  <span>{t("library.show.all")}</span>
                </label>
              </div>
            </div>

            <div className="lib-browse-summary">
              <span>{activeServer.name}</span>
              <span>{folderCount} {t("library.folders")} · {videoCount} {t("library.videos")}</span>
            </div>

            {browseError && (
              <div className="lib-error" role="alert">
                <span>{browseError}</span>
                <button type="button" className="lib-button ghost small" onClick={() => loadPath(activeServer, currentPath)}>{t("library.retry")}</button>
              </div>
            )}
            {playError && (
              <div className="lib-error" role="alert">
                <span>{playError}</span>
                <button type="button" className="lib-button ghost small" onClick={() => setPlayError(null)}>{t("library.dismiss")}</button>
              </div>
            )}

            {loading ? (
              <div className={`lib-grid ${viewMode}`}>
                {Array.from({ length: 12 }).map((_, index) => (
                  <div key={index} className="lib-skeleton-card">
                    <span className="lib-skeleton-poster" />
                    <span className="lib-skeleton-line" />
                    <span className="lib-skeleton-line short" />
                  </div>
                ))}
              </div>
            ) : visibleItems.length === 0 ? (
              <div className="lib-empty-card">
                <h3>{t("library.empty.folder")}</h3>
                <p>{t("library.empty.folder.hint")}</p>
              </div>
            ) : (
              <>
                {posterMode && seriesGroups.length > 0 && (
                  <div className="lib-series-row">
                    {seriesGroups.map((group) => {
                      const key = seriesMetaKey(activeServer.id, currentPath, group.title);
                      const override = meta[key] ?? null;
                      return (
                        <SeriesCard
                          key={group.title}
                          group={group}
                          serverId={activeServer.id}
                          onOpen={() => setSeriesOpen(group)}
                          override={override}
                          onEdit={() => setEditTarget({ key, title: override?.title || group.title, override })}
                        />
                      );
                    })}
                  </div>
                )}
                {posterMode && viewMode === "grid" ? (
                  <>
                <div className="lib-grid">
                  {shownGridItems.map((item) => (
                    <MediaCard
                      key={item.id}
                      item={item}
                      serverId={activeServer.id}
                      coverPath={coverPathFor(item)}
                      contextName={contextName}
                      onOpen={() => enterItem(item)}
                      onInfo={() => setDetailOpen({ item, contextName })}
                      onEdit={() => setEditTarget({
                        key: itemMetaKey(activeServer.id, item.id),
                        title: meta[itemMetaKey(activeServer.id, item.id)]?.title || item.name,
                        override: meta[itemMetaKey(activeServer.id, item.id)] ?? null,
                      })}
                      onContextMenu={(event) => {
                        event.preventDefault();
                        setCtxMenu({ x: event.clientX, y: event.clientY, item });
                      }}
                      override={meta[itemMetaKey(activeServer.id, item.id)] ?? null}
                    />
                  ))}
                </div>
                {gridItems.length > limit && (
                  <button type="button" className="lib-load-more" onClick={() => setLimit((value) => value + 120)}>
                    {t("library.load.more")}
                  </button>
                )}
              </>
            ) : (
              <>
                <div className="lib-list">
                  {shownItems.map((item) => (
                    <MediaListRow
                      key={item.id}
                      item={item}
                      onOpen={() => enterItem(item)}
                      onContextMenu={(event) => {
                        event.preventDefault();
                        setCtxMenu({ x: event.clientX, y: event.clientY, item });
                      }}
                    />
                  ))}
                </div>
                {displayItems.length > limit && (
                  <button type="button" className="lib-load-more" onClick={() => setLimit((value) => value + 120)}>
                    {t("library.load.more")}
                  </button>
                )}
              </>
                )}
              </>
            )}
          </main>
        )}

        {tab === "search" && (
          <main className="lib-page">
            <div className="lib-page-head">
              <div>
                <span className="lib-eyebrow">SEARCH</span>
                <h1>{t("library.search")}</h1>
              </div>
              <span className="lib-section-count">
                {query.trim() ? `“${query.trim()}”` : ""}
              </span>
            </div>

            {!query.trim() ? (
              <div className="lib-empty-card">
                <h3>{t("library.search.empty.title")}</h3>
                <p>{t("library.search.empty.hint")}</p>
              </div>
            ) : (
              <>
                {catalogMatches.length > 0 && (
                  <section className="lib-section">
                    <div className="lib-section-head">
                      <h2>{t("library.search.catalog")}</h2>
                      <span className="lib-section-count">{catalogMatches.length}</span>
                    </div>
                    <div className="lib-catalog-grid">
                      {catalogMatches.map((entry) => {
                        const key = entry.kind === "show"
                          ? seriesMetaKey(entry.serverId, entry.path, entry.title)
                          : itemMetaKey(entry.serverId, entry.itemId);
                        const override = meta[key] ?? null;
                        return (
                          <button
                            key={`${entry.kind}:${entry.serverId}:${entry.itemId}`}
                            type="button"
                            className="lib-continue-card lib-catalog-card"
                            onClick={() => (entry.kind === "show"
                              ? void openCatalogShow(entry)
                              : openCatalogMovie(entry))}
                            title={override?.title || entry.title}
                          >
                            <Poster
                              name={entry.title}
                              kind={entry.kind === "show" ? "series" : "video"}
                              tmdbDirectory={entry.kind === "show"}
                              contextName={entry.year ?? ""}
                              overridePoster={override?.poster ?? null}
                            />
                            <span className="lib-card-title">{override?.title || entry.title}</span>
                            <span className="lib-card-meta">
                              {entry.kind === "show"
                                ? `${entry.seasons} ${t("library.seasons")} · ${entry.episodes} ${t("library.episodes")}`
                                : (entry.year ?? t("library.kind.video"))}
                            </span>
                          </button>
                        );
                      })}
                    </div>
                  </section>
                )}

                {folderMatches.length > 0 && (
                  <section className="lib-section">
                    <div className="lib-section-head">
                      <h2>{t("library.search.folder")}</h2>
                      <span className="lib-section-count">{folderMatches.length}</span>
                    </div>
                    <div className="lib-list">
                      {folderMatches.map((item) => (
                        <MediaListRow
                          key={item.id}
                          item={item}
                          onOpen={() => enterItem(item)}
                          onContextMenu={(event) => {
                            event.preventDefault();
                            setCtxMenu({ x: event.clientX, y: event.clientY, item });
                          }}
                        />
                      ))}
                    </div>
                  </section>
                )}

                <section className="lib-section">
                  <div className="lib-section-head">
                    <h2>{t("library.search.deep")}</h2>
                    <span className="lib-section-count">
                      {searching ? t("library.search.searching") : (searchResults?.length ?? 0)}
                    </span>
                  </div>
                  {searchResults === null || searching ? (
                    <div className="lib-empty-card small">
                      <p>{searching ? t("library.search.searching") : t("library.search.idle")}</p>
                      {!searching && (
                        <button type="button" className="lib-button accent" onClick={() => void deepSearch(query)}>
                          {t("library.search.go")}
                        </button>
                      )}
                    </div>
                  ) : searchResults.length === 0 ? (
                    <div className="lib-empty-card small">
                      <p>{t("library.search.none")}</p>
                    </div>
                  ) : (
                    <div className="lib-list">
                      {searchResults.map((item) => (
                        <MediaListRow
                          key={item.id}
                          item={item}
                          onOpen={() => {
                            if (item.isDirectory) {
                              // A matching folder: browse it, so the user lands
                              // in the show instead of a dead end.
                              const server = servers[0];
                              if (!server) return;
                              setActiveServer(server);
                              setCrumbs([{ path: "", name: server.name }, { path: item.id, name: item.name }]);
                              setTab("browse");
                              loadPath(server, item.id);
                              return;
                            }
                            const server = servers[0];
                            if (!server) return;
                            setActiveServer(server);
                            playMediaItem(item);
                          }}
                          onContextMenu={(event) => {
                            event.preventDefault();
                            setCtxMenu({ x: event.clientX, y: event.clientY, item });
                          }}
                        />
                      ))}
                    </div>
                  )}
                </section>
              </>
            )}
          </main>
        )}

        {tab === "history" && (
          <main className="lib-page">
            <div className="lib-page-head">
              <div>
                <span className="lib-eyebrow">{t("library.continue")}</span>
                <h1>{t("library.history")}</h1>
              </div>
              {history.length > 0 && (
                <button type="button" className="lib-button ghost" onClick={clearHistory}>{t("history.clear")}</button>
              )}
            </div>
            {historyError && <div className="lib-error" role="alert">{historyError}</div>}
            {history.length === 0 ? (
              <div className="lib-empty-card">
                <h3>{t("library.history.empty")}</h3>
                <p>{t("library.history.hint")}</p>
              </div>
            ) : (
              <div className="lib-history-grid">
                {history.map((entry) => {
                  const progress = historyProgress(entry);
                  return (
                    <div key={entry.path} className="lib-history-card">
                      <button type="button" className="lib-history-main" onMouseEnter={() => preloadPath(entry.path)} onClick={() => playHistory(entry)} title={entry.title}>
                        <Poster
                          name={entry.title}
                          kind="video"
                          progress={progress}
                          completed={isCompleted(entry)}
                        />
                        <span className="lib-card-title">{entry.title}</span>
                        <span className="lib-card-meta">{formatHistorySubtitle(entry, Math.floor(Date.now() / 1000))}</span>
                      </button>
                      <button type="button" className="lib-history-delete" onClick={() => removeHistory(entry.path)} title={t("library.delete")}>×</button>
                    </div>
                  );
                })}
              </div>
            )}
          </main>
        )}

        {tab === "settings" && (
          <main className="lib-page settings">
            <div className="lib-page-head">
              <div>
                <span className="lib-eyebrow">INFUSE</span>
                <h1>{t("library.settings")}</h1>
              </div>
            </div>
            <section className="lib-panel">
              <h2>{t("settings.general.language")}</h2>
              <p>{t("settings.language.hint")}</p>
              <select className="lib-select wide" value={lang} onChange={(event) => setLang(event.target.value as typeof lang)}>
                <option value="system">{t("settings.language.system")}</option>
                <option value="en">English</option>
                <option value="zh-Hans">简体中文</option>
                <option value="zh-Hant">繁體中文</option>
                <option value="ja">日本語</option>
                <option value="ko">한국어</option>
                <option value="de">Deutsch</option>
                <option value="es">Español</option>
                <option value="fr">Français</option>
                <option value="pt-BR">Português (Brasil)</option>
              </select>
            </section>
            <section className="lib-panel openlist-settings-panel">
              <h2>OpenList 文件服务</h2>
              <p>管理内置文件服务、账号密码和连接端口。</p>
              <div className="openlist-settings-status">
                <span className={`openlist-dot ${openlist?.ready ? "on" : openlist?.running ? "starting" : ""}`} />
                <strong>{openlist?.ready ? "运行中" : openlist?.running ? "启动中" : "已停止"}</strong>
                {openlist && <span className="lib-muted">端口 {openlist.port}</span>}
                {openlist?.webdavUrl && <code>{openlist.webdavUrl}</code>}
              </div>
              {openlist && !openlist.installed && <p className="lib-error-inline">没有找到 openlist.exe，请确认它与 Infuse.exe 位于同一文件夹。</p>}
              <div className="openlist-settings-actions">
                <button type="button" className="lib-button accent" disabled={openlistBusy || Boolean(openlist?.running)} onClick={() => void runOpenlistAction(() => invoke("openlist_start"))}>启动</button>
                <button type="button" className="lib-button ghost" disabled={openlistBusy || !openlist?.running} onClick={() => void runOpenlistAction(() => invoke("openlist_stop"))}>停止</button>
                <button type="button" className="lib-button ghost" disabled={openlistBusy || !openlist?.running} onClick={() => void runOpenlistAction(() => invoke("openlist_restart"))}>重启</button>
                <button type="button" className="lib-button ghost" onClick={() => void runOpenlistAction(() => invoke("openlist_open_web"))}>打开 OpenList 后台</button>
              </div>
              <div className="openlist-settings-grid">
                <label htmlFor="lib-openlist-user">账号</label>
                <input id="lib-openlist-user" value={openlist?.username ?? "admin"} readOnly />
                <label htmlFor="lib-openlist-password">密码</label>
                <input id="lib-openlist-password" value={openlistPassword} onChange={(event) => setOpenlistPassword(event.target.value)} />
                <label htmlFor="lib-openlist-port">端口</label>
                <input id="lib-openlist-port" inputMode="numeric" value={openlistPort} onChange={(event) => setOpenlistPort(event.target.value.replace(/[^0-9]/g, ""))} />
              </div>
              <div className="openlist-settings-toggles">
                <label><input type="checkbox" checked={openlistAutoStart} onChange={(event) => setOpenlistAutoStart(event.target.checked)} /> 随 Infuse 启动</label>
                <label><input type="checkbox" checked={openlistBackground} onChange={(event) => setOpenlistBackground(event.target.checked)} /> 最小化到托盘时保持运行</label>
              </div>
              <div className="openlist-settings-actions">
                <button type="button" className="lib-button accent" disabled={openlistBusy} onClick={() => void saveOpenlistSettings()}>{openlistBusy ? "保存中…" : "保存设置"}</button>
                {openlistMessage && <span className="lib-muted">{openlistMessage}</span>}
                {openlistError && <span className="lib-error-inline">{openlistError}</span>}
              </div>
            </section>
            <section className="lib-panel">
              <h2>{t("settings.tmdb.title")}</h2>
              <p>{t("settings.tmdb.hint")}</p>
              <div className="lib-key-row">
                <input
                  className="lib-key-input"
                  type="text"
                  value={tmdbKey}
                  spellCheck={false}
                  autoComplete="off"
                  autoCapitalize="off"
                  placeholder={t("settings.tmdb.placeholder")}
                  aria-label={t("settings.tmdb.title")}
                  disabled={!tmdbLoaded}
                  onChange={(event) => { setTmdbKey(event.target.value); setTmdbState("idle"); }}
                />
                <button
                  type="button"
                  className="lib-button accent"
                  onClick={() => void saveTmdbKey()}
                  disabled={!tmdbLoaded || tmdbState === "saving"}
                >
                  {t("settings.tmdb.save")}
                </button>
              </div>
              {tmdbState === "saved" && <p className="lib-muted">{t("settings.tmdb.saved")}</p>}
              {tmdbState === "failed" && <p className="lib-error-inline">{t("settings.tmdb.failed")}</p>}
            </section>
            <section className="lib-panel">
              <h2>弹弹play 弹幕 API 凭证</h2>
              <p>用于在播放时获取在线弹幕。在 dev.dandanplay.com 创建应用并审核通过后获取 AppId 与 AppSecret（两个任选其一）；凭证只保存在本机，不会上传或写入源码仓库。留空则使用内置公开弹幕源。</p>
              <div className="lib-key-row">
                <input
                  className="lib-key-input"
                  type="text"
                  value={danmakuAppId}
                  spellCheck={false}
                  autoComplete="off"
                  autoCapitalize="off"
                  placeholder="AppId"
                  aria-label="弹幕 AppId"
                  disabled={!danmakuLoaded}
                  onChange={(event) => { setDanmakuAppId(event.target.value); setDanmakuState("idle"); }}
                />
                <input
                  className="lib-key-input"
                  type="password"
                  value={danmakuAppSecret}
                  spellCheck={false}
                  autoComplete="off"
                  autoCapitalize="off"
                  placeholder="AppSecret"
                  aria-label="弹幕 AppSecret"
                  disabled={!danmakuLoaded}
                  onChange={(event) => { setDanmakuAppSecret(event.target.value); setDanmakuState("idle"); }}
                />
                <button
                  type="button"
                  className="lib-button accent"
                  onClick={() => void saveDanmakuCred()}
                  disabled={!danmakuLoaded || danmakuState === "saving"}
                >
                  {danmakuState === "saving" ? "保存中…" : "保存"}
                </button>
              </div>
              {danmakuState === "saved" && <p className="lib-muted">已保存，播放时点弹幕按钮即可加载在线弹幕。</p>}
              {danmakuState === "failed" && <p className="lib-error-inline">保存失败。</p>}
            </section>
            <section className="lib-panel">
              <h2>{t("settings.duplicates")}</h2>
              <p>{t("settings.duplicates.hint")}</p>
              <button
                type="button"
                className="lib-button accent"
                onClick={() => void scanDuplicates()}
                disabled={dupScanning || servers.length === 0}
              >
                {dupScanning ? t("settings.duplicates.scanning") : t("settings.duplicates.scan")}
              </button>
              {dupMessage && <p className="lib-muted">{dupMessage}</p>}
              {duplicates !== null && duplicates.length > 0 && (
                <div className="lib-dup-list">
                  {duplicates.map((group) => (
                    <div key={group.title} className="lib-dup-group">
                      <strong className="lib-dup-title">{group.title}</strong>
                      {group.copies.map((copy) => (
                        <div key={copy.itemId} className="lib-dup-copy">
                          <span className="lib-dup-name">{copy.name}</span>
                          <span className="lib-dup-folder" title={copy.folder}>
                            {copy.folder}
                          </span>
                          <span className="lib-dup-size">
                            {copy.size > 0 ? `${(copy.size / (1024 * 1024 * 1024)).toFixed(2)} GB` : ""}
                          </span>
                        </div>
                      ))}
                    </div>
                  ))}
                </div>
              )}
            </section>
            <section className="lib-panel">
              <h2>{t("settings.window")}</h2>
              {displayInfo && <p className="lib-muted">{t("settings.display")}: {displayInfo}</p>}
              <p>{closeChoice === "minimize"
                ? t("settings.tray.current.minimize")
                : closeChoice === "quit"
                  ? t("settings.tray.current.quit")
                  : t("settings.tray.current.ask")}</p>
              <p>{t("settings.window.hint")}</p>
              {closeChoice !== null && (
                <button
                  type="button"
                  className="lib-button ghost small"
                  onClick={() => {
                    void invoke("close_choice_reset")
                      .then(() => setCloseChoice(null))
                      .catch(() => {});
                  }}
                >
                  {t("settings.tray.reset")}
                </button>
              )}
              <button type="button" className="lib-button accent" onClick={() => void invoke("quit_app")}>
                {t("settings.quit")}
              </button>
            </section>
            <section className="lib-panel">
              <h2>{t("settings.mouse")}</h2>
              <label className="lib-check">
                <input
                  type="checkbox"
                  checked={mouseClickPause}
                  onChange={(event) => {
                    const next = event.target.checked;
                    setMouseClickPause(next);
                    saveStored(MOUSE_KEY, next ? "on" : "off");
                    window.dispatchEvent(new Event("brushplayer:mouse"));
                  }}
                />
                <span>{t("settings.mouse.click")}</span>
              </label>
              <p className="lib-muted">{t("settings.mouse.hint")}</p>
              <label className="lib-check">
                <span>{t("settings.seek")}</span>
                <select
                  className="lib-select"
                  value={seekStep}
                  onChange={(event) => {
                    setSeekStep(event.target.value as typeof seekStep);
                    saveStored("brushplayer.seekStep", event.target.value);
                    window.dispatchEvent(new Event("brushplayer:seek"));
                  }}
                >
                  {["5", "10", "15", "30"].map((value) => (
                    <option key={value} value={value}>{value} {t("settings.seek.unit")}</option>
                  ))}
                </select>
              </label>
            </section>
            <section className="lib-panel">
              <h2>{t("settings.player")}</h2>
              <p>{t("settings.player.hint")}</p>
              <button
                type="button"
                className="lib-button accent"
                onClick={() => {
                  void invoke<string>("register_as_player")
                    .then((message) => setAssocMessage(message))
                    .catch((error) => setAssocMessage(String(error)));
                }}
              >
                {t("settings.player.button")}
              </button>
              {assocMessage && <p className="lib-muted">{assocMessage}</p>}
            </section>
            <section className="lib-panel">
              <h2>{t("settings.logs")}</h2>
              <p>{t("settings.logs.hint")}</p>
              <div className="lib-log-actions">
                <button
                  type="button"
                  className="lib-button accent small"
                  onClick={() => {
                    void invoke<string>("read_log")
                      .then(async (text) => {
                        await navigator.clipboard.writeText(text);
                        setLogPath(t("settings.logs.copied"));
                      })
                      .catch(() => setLogPath(t("settings.logs.copy.failed")));
                  }}
                >
                  {t("settings.logs.copy")}
                </button>
                <button
                  type="button"
                  className="lib-button ghost small"
                  onClick={() => {
                    void invoke<string>("export_log")
                      .then((path) => setLogPath(path))
                      .catch(() => setLogPath(t("settings.logs.copy.failed")));
                  }}
                >
                  {t("settings.logs.export")}
                </button>
                <button
                  type="button"
                  className="lib-button ghost small"
                  onClick={() => {
                    void invoke<string>("open_log_dir")
                      .then((path) => setLogPath(path))
                      .catch(() => {});
                  }}
                >
                  {t("settings.logs.open")}
                </button>
              </div>
              {logPath && <p className="lib-muted">{logPath}</p>}
              <button
                type="button"
                className="lib-button ghost small"
                onClick={() => {
                  void invoke("open_default_apps").catch(() => {});
                }}
              >
                {t("settings.player.open.defaults")}
              </button>
            </section>
            <section className="lib-panel diagnostics-panel">
              <h2>{t("diagnostics.title")}</h2>
              <p>{t("diagnostics.hint")}</p>
              <div className="lib-log-actions">
                <button
                  type="button"
                  className="lib-button accent small"
                  disabled={diagnosticsBusy}
                  onClick={() => void runDiagnostics()}
                >
                  {diagnosticsBusy ? t("diagnostics.running") : t("diagnostics.run")}
                </button>
                <button
                  type="button"
                  className="lib-button ghost small"
                  disabled={diagnosticsExportBusy}
                  onClick={() => void exportDiagnostics()}
                >
                  {diagnosticsExportBusy ? t("diagnostics.exporting") : t("diagnostics.export")}
                </button>
                <button
                  type="button"
                  className="lib-button ghost small"
                  disabled={diagnosticsCopyBusy}
                  onClick={() => void copyDiagnostics()}
                >
                  {diagnosticsCopyBusy ? t("diagnostics.copying") : t("diagnostics.copy")}
                </button>
                <button
                  type="button"
                  className="lib-button ghost small"
                  disabled={diagnosticsFolderBusy}
                  onClick={() => void openDiagnosticsFolder()}
                >
                  {diagnosticsFolderBusy ? t("diagnostics.openingFolder") : t("diagnostics.openFolder")}
                </button>
              </div>
              {diagnosticsMessage && <p className="lib-muted">{diagnosticsMessage}</p>}
              {diagnosticsError && <p className="lib-error-inline">{diagnosticsError}</p>}
              {diagnostics && (
                <div className="diagnostics-report">
                  <div className="diagnostics-grid">
                    <div className="diagnostics-card">
                      <span className="diagnostics-label">{t("diagnostics.player")}</span>
                      <strong>
                        v{diagnostics.appVersion} · {diagnostics.os} ({diagnostics.architecture})
                      </strong>
                      <span className={diagnostics.playerAvailable ? "diagnostics-ok" : "diagnostics-bad"}>
                        {diagnostics.playerAvailable
                          ? t("diagnostics.engineAvailable")
                          : t("diagnostics.engineMissing")}
                      </span>
                      <span className="diagnostics-hint">
                        {diagnostics.playerConnected
                          ? t("diagnostics.sessionActive")
                          : t("diagnostics.sessionIdle")}
                      </span>
                    </div>
                    <div className="diagnostics-card">
                      <span className="diagnostics-label">{t("diagnostics.openlist")}</span>
                      <strong>
                        {t("diagnostics.openlistPort")} {diagnostics.openlistPort}
                      </strong>
                      <span className={diagnostics.openlistReady ? "diagnostics-ok" : "diagnostics-bad"}>
                        {diagnostics.openlistRunning
                          ? t("diagnostics.connected")
                          : t("diagnostics.disconnected")}
                        {" · "}
                        {diagnostics.openlistReady
                          ? t("diagnostics.ready")
                          : t("diagnostics.notReady")}
                      </span>
                      {!diagnostics.openlistInstalled && (
                        <span className="diagnostics-bad">{t("diagnostics.openlistMissing")}</span>
                      )}
                    </div>
                  </div>
                  <div className="diagnostics-block">
                    <span className="diagnostics-label">{t("diagnostics.serverSources")}</span>
                    {diagnostics.servers.length === 0 ? (
                      <p className="lib-muted">{t("diagnostics.noServers")}</p>
                    ) : (
                      <ul className="diagnostics-list">
                        {diagnostics.servers.map((probe, index) => (
                          <li key={`${probe.kind}-${index}`}>
                            <span className={probe.ok ? "diagnostics-ok" : "diagnostics-bad"}>
                              {probe.ok ? t("diagnostics.ok") : t("diagnostics.failed")}
                            </span>
                            <span className="diagnostics-source-kind">{probe.kind}</span>
                            <span className="lib-muted">
                              {t("diagnostics.elapsed").replace("{ms}", String(probe.elapsedMs))}
                              {probe.errorCode ? ` · ${probe.errorCode}` : ""}
                            </span>
                          </li>
                        ))}
                      </ul>
                    )}
                  </div>
                  <div className="diagnostics-block">
                    <span className="diagnostics-label">{t("diagnostics.errors")}</span>
                    {Object.keys(diagnostics.recentErrorCounts).length === 0 ? (
                      <p className="lib-muted">{t("diagnostics.noErrors")}</p>
                    ) : (
                      <>
                        <ul className="diagnostics-list">
                          {Object.entries(diagnostics.recentErrorCounts)
                            .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
                            .map(([category, count]) => (
                              <li key={category}>
                                <span className="diagnostics-source-kind">{category}</span>
                                <span className="lib-muted">× {count}</span>
                              </li>
                            ))}
                        </ul>
                        {diagnostics.recentErrors.length > 0 && (
                          <ul className="diagnostics-samples">
                            {diagnostics.recentErrors.map((sample, index) => (
                              <li key={`${sample}-${index}`}>{sample}</li>
                            ))}
                          </ul>
                        )}
                      </>
                    )}
                  </div>
                </div>
              )}
            </section>
            <section className="lib-panel">
              <h2>{t("library.about")}</h2>
              <p>Infuse · v{appVersion}</p>
              <p className="lib-muted">{t("library.about.hint")}</p>
              <p className="lib-muted tmdb-notice">
                This product uses the TMDB API but is not endorsed or certified by TMDB.
              </p>
            </section>
          </main>
        )}
      </div>

      {posterMode && detailOpen && activeServer && (
        <DetailSheet
          item={detailOpen.item}
          contextName={detailOpen.contextName}
          serverId={activeServer.id}
          onClose={() => setDetailOpen(null)}
          onPlay={() => {
            const item = detailOpen.item;
            setDetailOpen(null);
            playMediaItem(item);
          }}
          override={meta[itemMetaKey(activeServer.id, detailOpen.item.id)] ?? null}
        />
      )}

      {seriesOpen && activeServer && (
        <SeriesSheet
          group={seriesOpen}
          serverId={activeServer.id}
          onClose={() => setSeriesOpen(null)}
          onPlay={playSeriesEpisode}
          onPreload={(item) => preloadItem(activeServer.id, item.id, activeServer.baseUrl)}
          override={meta[seriesMetaKey(activeServer.id, currentPath, seriesOpen.title)] ?? null}
        />
      )}

      {(ctxMenu || favMenu) && (
        <div
          className="lib-ctx-backdrop"
          onMouseDown={() => { setCtxMenu(null); setFavMenu(null); }}
          onContextMenu={(event) => { event.preventDefault(); setCtxMenu(null); setFavMenu(null); }}
        />
      )}

      {ctxMenu && (
        <div className="lib-ctx-menu" style={{ left: ctxMenu.x, top: ctxMenu.y }} role="menu">
          <button
            type="button"
            role="menuitem"
            onClick={() => {
              const item = ctxMenu.item;
              setCtxMenu(null);
              void toggleFavorite(item);
            }}
          >
            {favoriteFor(ctxMenu.item) ? t("favorites.remove") : t("favorites.add")}
          </button>
        </div>
      )}

      {favMenu && (
        <div className="lib-ctx-menu" style={{ left: favMenu.x, top: favMenu.y }} role="menu">
          <button
            type="button"
            role="menuitem"
            onClick={() => {
              const favorite = favMenu.favorite;
              setFavMenu(null);
              void invoke("favorites_remove", { id: favorite.id })
                .then(() => setFavorites((list) => list.filter((entry) => entry.id !== favorite.id)))
                .catch((error) => setPlayError(actionMessage(error, t)));
            }}
          >
            {t("favorites.remove")}
          </button>
        </div>
      )}

      {detailEntry && (
        <DetailSheet
          item={{
            id: detailEntry.itemId,
            name: detailEntry.itemName,
            isDirectory: false,
            size: 0,
            modifiedAt: null,
            mediaType: null,
          }}
          contextName={detailEntry.year ?? ""}
          serverId={detailEntry.serverId}
          onClose={() => setDetailEntry(null)}
          onPlay={() => {
            const entry = detailEntry;
            setDetailEntry(null);
            openCatalogMovie(entry);
          }}
          override={meta[itemMetaKey(detailEntry.serverId, detailEntry.itemId)] ?? null}
        />
      )}

      {movieParts && (
        <MoviePartsSheet
          title={movieParts.entry.title}
          parts={movieParts.parts}
          serverId={movieParts.entry.serverId}
          year={movieParts.entry.year}
          onClose={() => setMovieParts(null)}
          onPlay={(part) => {
            const entry = movieParts.entry;
            setMovieParts(null);
            playCatalogEntry(entry, part);
          }}
          onPreload={(part) => {
            const entry = movieParts.entry;
            const server = serverForCatalogEntry(entry);
            preloadItem(entry.serverId, part.itemId, server?.baseUrl ?? entry.serverBaseUrl);
          }}
        />
      )}

      {showPreview?.loading && (
        <div className="lib-modal-backdrop">
          <section className="lib-modal lib-loading-modal" role="status">
            <span className="lib-loading-spinner" aria-hidden="true" />
            <p>{t("library.loading")}</p>
          </section>
        </div>
      )}

      {showPreview?.group && (
        <SeriesSheet
          group={showPreview.group}
          serverId={showPreview.entry.serverId}
          onClose={() => setShowPreview(null)}
          onPlay={playPreviewEpisode}
          onPreload={(item) => {
            const server = serverForCatalogEntry(showPreview.entry);
            preloadItem(showPreview.entry.serverId, item.id, server?.baseUrl ?? showPreview.entry.serverBaseUrl);
          }}
          override={null}
          progressOf={progressForItem}
        />
      )}

      {editTarget && (
        <MetadataSheet
          title={editTarget.title}
          override={editTarget.override}
          onClose={() => setEditTarget(null)}
          onSave={(value) => saveMeta(editTarget.key, value)}
        />
      )}

      {formOpen && (
        <ServerForm
          editing={formOpen.editing}
          onCancel={() => setFormOpen(null)}
          onSaved={onSaved}
        />
      )}
    </div>
  );
}

function ServerForm({
  editing,
  onCancel,
  onSaved,
}: {
  editing: ServerSource | null;
  onCancel: () => void;
  onSaved: (server: ServerSource) => void;
}) {
  const { t } = useI18n();
  const initial = useMemo<FormState>(() => {
    if (!editing) return EMPTY_FORM;
    if (editing.kind === "local") return { ...EMPTY_FORM, kind: "smb", name: editing.name };
    try {
      const url = new URL(editing.baseUrl);
      return {
        kind: editing.kind === "smb" ? "smb" : "webdav",
        name: editing.name,
        host: url.hostname,
        port: url.port || (editing.kind === "smb" ? "445" : url.protocol === "https:" ? "443" : "80"),
        path: url.pathname === "/" ? "" : url.pathname || (editing.kind === "smb" ? "" : "/dav"),
        https: url.protocol !== "http:",
        username: editing.username,
        password: "",
      };
    } catch {
      return { ...EMPTY_FORM, name: editing.name, username: editing.username };
    }
  }, [editing]);
  const [form, setForm] = useState<FormState>(initial);
  const [busy, setBusy] = useState(false);
  const [testState, setTestState] = useState<"idle" | "testing" | "ok" | "failed">("idle");
  const [message, setMessage] = useState<string | null>(null);
  const originalPassword = useRef(editing?.password ?? "");

  const set = <K extends keyof FormState>(key: K, value: FormState[K]) => {
    setForm((current) => ({ ...current, [key]: value }));
    setTestState("idle");
    setMessage(null);
  };

  const baseUrl = composeBaseUrl(form);
  const canSave = form.host.trim() !== "" && (form.kind !== "smb" || form.path.trim() !== "") && !busy;

  const test = () => {
    if (!form.host.trim()) return;
    setBusy(true);
    setTestState("testing");
    setMessage(null);
    void invoke("servers_test_draft", {
      kind: form.kind,
      baseUrl,
      username: form.username,
      password: form.password || originalPassword.current,
    })
      .then(() => {
        setTestState("ok");
        setMessage(t("server.test.ok"));
      })
      .catch((error) => {
        setTestState("failed");
        setMessage(serverErrorMessage(error, t));
      })
      .finally(() => setBusy(false));
  };

  const save = () => {
    if (!canSave) return;
    setBusy(true);
    setMessage(null);
    if (editing) {
      const source: ServerSource = {
        ...editing,
        kind: form.kind,
        name: form.name.trim() || form.host.trim(),
        baseUrl,
        username: form.username,
        password: editing.password,
      };
      void invoke<boolean>("servers_update", {
        source,
        password: form.password === "" ? null : form.password,
      })
        .then(() => onSaved({ ...source, password: form.password || editing.password }))
        .catch((error) => setMessage(serverErrorMessage(error, t)))
        .finally(() => setBusy(false));
      return;
    }
    void invoke<ServerSource>("servers_add", {
      kind: form.kind,
      name: form.name.trim() || form.host.trim(),
      baseUrl,
      username: form.username,
      password: form.password,
    })
      .then(onSaved)
      .catch((error) => setMessage(serverErrorMessage(error, t)))
      .finally(() => setBusy(false));
  };

  return (
    <div className="lib-modal-backdrop" onMouseDown={(event) => { if (event.target === event.currentTarget) onCancel(); }}>
      <section className="lib-modal" role="dialog" aria-modal="true" aria-label={editing ? t("server.edit") : t("server.add")}>
        <div className="lib-modal-head">
          <div>
            <span className="lib-eyebrow">{form.kind === "smb" ? "SMB" : "ALIST · WEBDAV"}</span>
            <h2>{editing ? t("server.edit") : t("server.add")}</h2>
          </div>
          <button type="button" className="lib-round-button" onClick={onCancel} title={t("library.cancel")}>×</button>
        </div>
        <form
          className="lib-form"
          onSubmit={(event) => {
            event.preventDefault();
            save();
          }}
        >
          <label className="lib-field">
            <span>{t("server.type")}</span>
            <select
              value={form.kind}
              disabled={Boolean(editing)}
              onChange={(event) => {
                const kind = event.target.value as FormState["kind"];
                setForm((current) => ({
                  ...current,
                  kind,
                  port: kind === "smb" ? "445" : "5244",
                  path: kind === "smb" ? "" : "/dav",
                  https: kind === "smb" ? false : current.https,
                }));
                setTestState("idle");
                setMessage(null);
              }}
            >
              <option value="webdav">WebDAV</option>
              <option value="smb">SMB (Windows share)</option>
            </select>
          </label>
          <label className="lib-field">
            <span>{t("server.name")}</span>
            <input value={form.name} onChange={(event) => set("name", event.target.value)} placeholder="我的 AList" autoFocus />
          </label>
          <div className="lib-form-row">
            <label className="lib-field grow">
              <span>{t("server.address")}</span>
                <input value={form.host} onChange={(event) => set("host", event.target.value)} placeholder="192.168.1.10" spellCheck={false} />
            </label>
            <label className="lib-field narrow">
              <span>{t("server.port")}</span>
                <input value={form.port} onChange={(event) => set("port", event.target.value)} placeholder={form.kind === "smb" ? "445" : "5244"} inputMode="numeric" />
            </label>
          </div>
          <label className="lib-field">
            <span>{form.kind === "smb" ? t("server.share") : t("server.path")}</span>
            <input value={form.path} onChange={(event) => set("path", event.target.value)} placeholder={form.kind === "smb" ? "media" : "/dav"} spellCheck={false} />
          </label>
          {form.kind === "webdav" && <label className="lib-toggle-row">
            <span>
              <strong>{t("server.https")}</strong>
              <small>{form.https ? t("server.https.on") : t("server.https.off")}</small>
            </span>
            <input type="checkbox" checked={form.https} onChange={(event) => set("https", event.target.checked)} />
          </label>}
          <div className="lib-form-row">
            <label className="lib-field grow">
              <span>{t("server.username")}</span>
              <input value={form.username} onChange={(event) => set("username", event.target.value)} autoComplete="off" spellCheck={false} />
            </label>
            <label className="lib-field grow">
              <span>{t("server.password")}</span>
              <input type="password" value={form.password} onChange={(event) => set("password", event.target.value)} autoComplete="new-password" placeholder={editing ? t("server.password.keep") : ""} />
            </label>
          </div>
          <div className="lib-form-url">{baseUrl}</div>
          {message && (
            <div className={`lib-form-message ${testState === "ok" ? "ok" : "failed"}`} role="status">{message}</div>
          )}
          <div className="lib-modal-actions">
            <button type="button" className="lib-button ghost" onClick={test} disabled={busy || !form.host.trim() || (form.kind === "smb" && !form.path.trim())}>
              {testState === "testing" ? t("server.testing") : t("server.test")}
            </button>
            <span className="lib-spacer" />
            <button type="button" className="lib-button ghost" onClick={onCancel}>{t("library.cancel")}</button>
            <button type="submit" className="lib-button accent" disabled={!canSave}>
              {busy ? t("server.saving") : t("server.save.connect")}
            </button>
          </div>
        </form>
      </section>
    </div>
  );
}
