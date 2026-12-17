// Media-server domain types and pure functions, ported from the mac
// MediaServer.swift (MediaServerKind / MediaItem / MediaSortMode) and the
// AddServerForm URL composer in NetworkPanel.swift. The Rust backend
// (src-tauri/src/servers) is the source of truth for the wire format; the
// types below mirror its camelCase serde output. No React, no Tauri imports:
// everything here is unit-testable (tests/player-state.test.mjs).

/** mac MediaServerKind — the five server kinds the backend supports. */
export type ServerKind = "webdav" | "smb" | "ftp" | "emby" | "jellyfin";

/** mac MediaServerSource (servers_list/servers_add wire format). */
export interface ServerSource {
  id: string;
  kind: ServerKind;
  name: string;
  baseUrl: string;
  username: string;
  password: string;
}

/** mac MediaItem (servers_browse wire format). `modifiedAt` is a unix-seconds
 *  string (or ISO8601 text); `mediaType` is set for Emby/Jellyfin only. */
export interface MediaItem {
  id: string;
  name: string;
  isDirectory: boolean;
  size: number;
  modifiedAt: string | null;
  mediaType: "audio" | "video" | null;
}

/** mac MediaSortMode: name / modified / size. */
export type MediaSortMode = "name" | "modified" | "size";

/** mac MediaTypes.playableExtensions — the extension whitelist used to
 *  decide playability for filesystem-like kinds (webdav/smb/ftp). */
export const PLAYABLE_EXTENSIONS: ReadonlySet<string> = new Set([
  // Video
  "mkv", "mp4", "m4v", "avi", "mov", "webm", "flv", "wmv", "mpg", "mpeg",
  "ts", "m2ts", "mts", "vob", "3gp", "ogv", "rmvb", "iso", "m3u8",
  // Audio
  "mp3", "flac", "wav", "aac", "ogg", "opus", "m4a", "wma", "ape", "wv", "aiff", "alac",
]);

/** The extension of a display name: the segment after the last dot, when the
 *  dot is not the first character and is not inside a leading dotfile stem
 *  (mac NSString.pathExtension: ".hidden" has no extension). */
export function nameExtension(name: string): string {
  const base = name.slice(Math.max(name.lastIndexOf("/"), name.lastIndexOf("\\")) + 1);
  const dot = base.lastIndexOf(".");
  if (dot <= 0 || dot === base.length - 1) return "";
  return base.slice(dot + 1).toLowerCase();
}

/** mac MediaItem.isPlayable: directories never play; Emby/Jellyfin need a
 *  media type; filesystem kinds use the extension whitelist. */
export function isPlayable(item: MediaItem, kind: ServerKind): boolean {
  if (item.isDirectory) return false;
  if (kind === "emby" || kind === "jellyfin") return item.mediaType !== null;
  return PLAYABLE_EXTENSIONS.has(nameExtension(item.name));
}

/** Parses a MediaItem.modifiedAt string into a unix-seconds number, or null.
 *  The backend sends unix-seconds strings; ISO8601 text (Emby DateModified)
 *  is accepted as well. Non-finite/garbage values read as unknown. */
export function parseModifiedAt(value: string | null): number | null {
  if (typeof value !== "string" || value.trim() === "") return null;
  const text = value.trim();
  if (/^-?\d+$/.test(text)) {
    const seconds = Number(text);
    return Number.isFinite(seconds) ? seconds : null;
  }
  const parsed = Date.parse(text);
  return Number.isFinite(parsed) ? Math.floor(parsed / 1000) : null;
}

/** Natural, case-insensitive name comparison. Digit runs are compared as
 *  numbers, so "第2集" precedes "第10集" and "E02" precedes "E10". This is a
 *  deliberate Windows improvement over the mac browser's plain localized
 *  compare. A case-sensitive tiebreak keeps the comparator total. */
export function naturalCompare(left: string, right: string): number {
  const a = left.toLowerCase();
  const b = right.toLowerCase();
  let ai = 0;
  let bi = 0;
  while (ai < a.length && bi < b.length) {
    const aDigit = a.charCodeAt(ai) >= 48 && a.charCodeAt(ai) <= 57;
    const bDigit = b.charCodeAt(bi) >= 48 && b.charCodeAt(bi) <= 57;
    if (aDigit && bDigit) {
      let ae = ai;
      let be = bi;
      while (ae < a.length && a.charCodeAt(ae) >= 48 && a.charCodeAt(ae) <= 57) ae += 1;
      while (be < b.length && b.charCodeAt(be) >= 48 && b.charCodeAt(be) <= 57) be += 1;
      const an = a.slice(ai, ae).replace(/^0+(?=\d)/, "");
      const bn = b.slice(bi, be).replace(/^0+(?=\d)/, "");
      if (an.length !== bn.length) return an.length < bn.length ? -1 : 1;
      if (an !== bn) return an < bn ? -1 : 1;
      ai = ae;
      bi = be;
      continue;
    }
    const ac = a.codePointAt(ai) ?? 0;
    const bc = b.codePointAt(bi) ?? 0;
    if (ac !== bc) return ac < bc ? -1 : 1;
    ai += ac > 0xffff ? 2 : 1;
    bi += bc > 0xffff ? 2 : 1;
  }
  if (ai < a.length) return 1;
  if (bi < b.length) return -1;
  if (left === right) return 0;
  return left < right ? -1 : 1;
}

/** Plain name comparison used as the final tiebreak; natural digits first,
 *  then exact/case-sensitive ordering. */
function compareNames(left: string, right: string): number {
  return naturalCompare(left, right);
}

/** Video extensions the library grid treats as playable. Audio, images and
 *  playlists stay hidden by default even though mpv can open them. */
const VIDEO_EXTENSIONS: ReadonlySet<string> = new Set([
  "mkv", "mp4", "m4v", "mov", "avi", "wmv", "flv", "webm", "mpg", "mpeg",
  "ts", "m2ts", "mts", "vob", "3gp", "ogm", "ogv", "rm", "rmvb", "asf",
  "divx", "f4v", "mxf", "wtv", "iso",
]);

const SUBTITLE_EXTENSIONS: ReadonlySet<string> = new Set([
  "srt", "ass", "ssa", "sub", "idx", "vtt", "sup",
]);

export function isVideoFile(name: string): boolean {
  return VIDEO_EXTENSIONS.has(nameExtension(name));
}

export function isSubtitleFile(name: string): boolean {
  return SUBTITLE_EXTENSIONS.has(nameExtension(name));
}

/** A poster/cover image in the same directory, keyed by the video's stem. */
export function coverCandidateFor(name: string, items: MediaItem[]): MediaItem | null {
  const dot = name.lastIndexOf(".");
  if (dot <= 0) return null;
  const stem = name.slice(0, dot).toLowerCase();
  const images = items.filter((item) => !item.isDirectory && ["jpg", "jpeg", "png", "webp"].includes(nameExtension(item.name)));
  return images.find((item) => {
    const itemDot = item.name.lastIndexOf(".");
    return itemDot > 0 && item.name.slice(0, itemDot).toLowerCase() === stem;
  }) ?? images.find((item) => ["poster", "folder", "cover", "thumb"].includes(item.name.slice(0, item.name.lastIndexOf(".")).toLowerCase())) ?? null;
}

/** Date comparison: known dates order before unknown ones regardless of
 *  direction (mac compareDates: unknown is always last, never falling back
 *  to a name comparison). */
function compareDates(left: number | null, right: number | null, ascending: boolean): number {
  if (left !== null && right !== null) {
    if (left === right) return 0;
    return directional(left < right ? -1 : 1, ascending);
  }
  if (left !== null && right === null) return -1;
  if (left === null && right !== null) return 1;
  return 0;
}

function directional(result: number, ascending: boolean): number {
  return ascending ? result : -result;
}

/** mac MediaSortMode.compare, as a comparator for Array.prototype.sort:
 *  - name: directories first (regardless of direction), then names.
 *  - modified: dates mixed (folders and files together), unknown last,
 *    ties fall back to the name (always ascending).
 *  - size: directories sink to the bottom (regardless of direction) and
 *    order among themselves by date; files compare by size.
 *  The final tiebreak is name (ascending) then id, so the sort is total. */
export function compareMediaItems(
  left: MediaItem,
  right: MediaItem,
  mode: MediaSortMode,
  ascending: boolean,
): number {
  switch (mode) {
    case "name": {
      if (left.isDirectory !== right.isDirectory) return left.isDirectory ? -1 : 1;
      const name = directional(compareNames(left.name, right.name), ascending);
      if (name !== 0) return name;
      break;
    }
    case "modified": {
      const date = compareDates(
        parseModifiedAt(left.modifiedAt), parseModifiedAt(right.modifiedAt), ascending,
      );
      if (date !== 0) return date;
      break;
    }
    case "size": {
      if (left.isDirectory !== right.isDirectory) return left.isDirectory ? 1 : -1;
      if (left.isDirectory) {
        const date = compareDates(
          parseModifiedAt(left.modifiedAt), parseModifiedAt(right.modifiedAt), ascending,
        );
        if (date !== 0) return date;
      } else if (left.size !== right.size) {
        return directional(left.size < right.size ? -1 : 1, ascending);
      }
      break;
    }
  }
  // Shared fallback: ascending name, then exact name, then id.
  const name = compareNames(left.name, right.name);
  if (name !== 0) return name;
  if (left.id < right.id) return -1;
  if (left.id > right.id) return 1;
  return 0;
}

/** mac MediaSortMode.apply: returns a new sorted array. */
export function sortMediaItems(items: MediaItem[], mode: MediaSortMode, ascending: boolean): MediaItem[] {
  return [...items].sort((left, right) => compareMediaItems(left, right, mode, ascending));
}

/** The structured add/edit form fields (mac AddServerForm state). */
export interface ServerFormFields {
  kind: ServerKind;
  name: string;
  scheme: "https" | "http";
  host: string;
  port: string;
  path: string;
  username: string;
  password: string;
}

export const EMPTY_SERVER_FORM: ServerFormFields = {
  kind: "webdav", name: "", scheme: "https", host: "", port: "", path: "",
  username: "", password: "",
};

/** mac AddServerForm.composedBaseURL: the connection string built from the
 *  structured fields. webdav/emby/jellyfin compose scheme://host[:port]
 *  (webdav appends the path); smb composes smb://host/share (path = share
 *  name); ftp composes ftp://host[:port][path]. */
export function composeBaseUrl(fields: ServerFormFields): string {
  const host = fields.host.trim();
  const port = fields.port.trim();
  let path = fields.path.trim();
  if (path !== "" && !path.startsWith("/")) path = `/${path}`;
  switch (fields.kind) {
    case "webdav": {
      let base = `${fields.scheme}://${host}`;
      if (port !== "") base += `:${port}`;
      if (path !== "") base += path;
      return base;
    }
    case "smb": {
      const share = path === "" ? "" : path.startsWith("/") ? path : `/${path}`;
      return `smb://${host}${share}`;
    }
    case "ftp": {
      let base = `ftp://${host}`;
      if (port !== "") base += `:${port}`;
      if (path !== "") base += path;
      return base;
    }
    case "emby":
    case "jellyfin": {
      let base = `${fields.scheme}://${host}`;
      if (port !== "") base += `:${port}`;
      return base;
    }
  }
}

/** mac AddServerForm.requiredFieldsFilled: a host is always required; SMB
 *  additionally needs the share name. */
export function requiredFieldsFilled(fields: ServerFormFields): boolean {
  if (fields.host.trim() === "") return false;
  if (fields.kind === "smb" && fields.path.trim() === "") return false;
  return true;
}

/** The display name a saved source gets: the typed title, or the host when
 *  the title was left empty (mac add(): name.isEmpty ? host : newName). */
export function serverDisplayName(fields: ServerFormFields): string {
  const title = fields.name.trim();
  return title !== "" ? title : fields.host.trim();
}

/** Decomposes a saved source's baseUrl back into the structured form fields
 *  so the edit form opens exactly as the server was added (mac
 *  prefillIfEditing). Unparseable URLs fall back to the raw string as host. */
export function formFieldsFromSource(source: ServerSource): ServerFormFields {
  const fields: ServerFormFields = {
    ...EMPTY_SERVER_FORM,
    kind: source.kind,
    name: source.name,
    username: source.username,
    password: source.password,
  };
  let url: URL | null = null;
  try {
    url = new URL(source.baseUrl);
  } catch {
    url = null;
  }
  if (url === null || url.host === "") {
    fields.host = source.baseUrl;
    return fields;
  }
  fields.scheme = url.protocol === "http:" ? "http" : "https";
  fields.host = url.hostname;
  fields.port = url.port !== "" ? url.port : "";
  if (source.kind === "smb") {
    // The path field is the share name; strip the leading slash.
    fields.path = url.pathname === "/" ? "" : url.pathname.replace(/^\//, "");
  } else {
    fields.path = url.pathname === "/" ? "" : url.pathname;
  }
  return fields;
}

/** scheme://host[:port] of a saved source for the card subtitle (mac
 *  ServersTab.hostLabel); falls back to the raw baseUrl. */
export function hostLabel(source: ServerSource): string {
  try {
    const url = new URL(source.baseUrl);
    if (url.host !== "") return url.port !== "" ? `${url.hostname}:${url.port}` : url.hostname;
  } catch {
    // Not a parseable absolute URL — show the raw string.
  }
  return source.baseUrl;
}

/** Human file size for browser rows (mac ByteCountFormatter .file style:
 *  binary units, one fraction digit under 1000). Zero/unknown sizes render
 *  as an empty string (the row hides the size column). */
export function formatItemSize(size: number): string {
  if (!Number.isFinite(size) || size <= 0) return "";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let value = size;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  const digits = unit === 0 || value >= 1000 ? 0 : value >= 100 ? 0 : 1;
  return `${value.toFixed(digits)} ${units[unit]}`;
}

/** Maps a Rust ServerError ({ code, message }) to a localized, user-facing
 * message. Known codes get their own strings (servers.error.<code>); the
 * raw backend message is never shown to users — it stays in the console. */
export function serverErrorMessage(
  error: unknown,
  t: (key: string) => string,
): string {
  if (typeof error === "object" && error !== null && "code" in error) {
    const code = (error as { code: unknown }).code;
    if (typeof code === "string" && code !== "") {
      const key = `servers.error.${code}`;
      const localized = t(key);
      // t() falls back to the key name when a translation is missing.
      if (localized !== key) return localized;
      console.warn("[servers] unlocalized error code:", code,
        (error as { message?: unknown }).message);
      return t("servers.error.generic");
    }
  }
  console.warn("[servers] unrecognized error shape:", error);
  return t("servers.error.generic");
}

/** One detected episode number in a filename. */
export interface EpisodeNumber {
  season: number;
  episode: number;
}

/** A folder's episodes collapsed into a single Infuse-style show entry. */
export interface SeriesGroup {
  title: string;
  seasons: number[];
  episodes: { item: MediaItem; season: number; episode: number }[];
}

const EPISODE_PATTERNS: RegExp[] = [
  /s(\d{1,2})[ ._-]*e(\d{1,3})/i,
  /(\d{1,2})x(\d{1,3})/i,
  /第\s*(\d{1,3})\s*[集话]/,
  /(?:ep|e)\s*[._ -]?(\d{1,3})/i,
  /(?:^|[._ -])(\d{1,3})(?:v\d+)?(?:[._ -]|$)/,
];

/** Parses S01E02, 1x02, 第3集, EP03, E03, [03] and numbered filenames.
 *  Four-digit years are intentionally not treated as episode numbers. */
/** "绝世网红10" / "01" → true; "红色警戒999" alone counts too, so the caller
 *  decides by quantity whether a folder is an episode sequence or a movie. */
function bareNumberSuffix(name: string): boolean {
  const stem = name.replace(/\.[^.]+$/, "");
  return /^(?:.*[^\d\s])?\s*\d{1,3}$/.test(stem);
}

export function parseEpisodeNumber(name: string, allowBareNumber = false): EpisodeNumber | null {
  const stem = name.replace(/\.[^.]+$/, "");
  const seasonMatch = /s(\d{1,2})[ ._-]*e(\d{1,3})/i.exec(stem);
  if (seasonMatch) return { season: Number(seasonMatch[1]), episode: Number(seasonMatch[2]) };
  const xMatch = /(\d{1,2})x(\d{1,3})/i.exec(stem);
  if (xMatch) return { season: Number(xMatch[1]), episode: Number(xMatch[2]) };
  const cnMatch = /第\s*([0-9一二三四五六七八九十两]{1,4})\s*[集话]/.exec(stem);
  if (cnMatch) {
    const episode = parseSeasonNumber(cnMatch[1]);
    if (episode !== null) return { season: 1, episode };
  }
  const epMatch = /(?:^|[._ \[-])(?:ep|e)[._ -]?(\d{1,3})(?![0-9])/i.exec(stem);
  if (epMatch) return { season: 1, episode: Number(epMatch[1]) };
  // A bare number is only an episode inside a season folder ("s02/01.mp4"):
  // "红色警戒999.mp4" is a movie, not episode 999.
  if (allowBareNumber) {
    const numeric = /(?:^|[._ \[-])(\d{1,3})(?:v\d+)?(?:[\] ._-]*)$/.exec(stem);
    if (numeric) return { season: 1, episode: Number(numeric[1]) };
    const suffix = /(?<!\d)(\d{1,3})(?:v\d+)?$/.exec(stem);
    if (suffix) return { season: 1, episode: Number(suffix[1]) };
    if (/^\d{1,3}$/.test(stem)) return { season: 1, episode: Number(stem) };
  }
  return null;
}

const CHINESE_DIGITS: Record<string, number> = {
  零: 0, 一: 1, 二: 2, 两: 2, 三: 3, 四: 4, 五: 5, 六: 6, 七: 7, 八: 8, 九: 9,
};

/** "3" / "03" / "十二" / "二十" → a number. */
export function parseSeasonNumber(text: string): number | null {
  const trimmed = text.trim();
  if (!trimmed) return null;
  if (/^\d{1,3}$/.test(trimmed)) return Number(trimmed);
  if (trimmed === "十") return 10;
  let total = 0;
  let current = 0;
  for (const char of trimmed) {
    if (char === "十") {
      total += (current || 1) * 10;
      current = 0;
    } else if (char in CHINESE_DIGITS) {
      current = CHINESE_DIGITS[char];
    } else {
      return null;
    }
  }
  return total + current;
}

const SEASON_NAME_RE = /^(?:s\s*(\d{1,2})|season\s*[\s._-]*(\d{1,3})|第\s*([0-9一二三四五六七八九十两]{1,4})\s*季|([0-9]{1,2})\s*季|specials?)$/i;
const SEASON_SUFFIX_RE = /[.\s_-]+(?:s\s*(\d{1,2})|season\s*[\s._-]*(\d{1,3})|第\s*([0-9一二三四五六七八九十两]{1,4})\s*季|([0-9]{1,2})\s*季)\s*$/i;

/** "s01", "S1", "Season 2", "第3季", "第三季", "1季" → the season number.
 *  Bare season folders carry no show name, which is exactly why a show must
 *  never be identified from them. */
export function seasonFolderNumber(name: string): number | null {
  const trimmed = name.trim();
  if (/^specials?$/i.test(trimmed)) return 0;
  const match = SEASON_NAME_RE.exec(trimmed);
  if (!match) return null;
  const raw = match[1] ?? match[2] ?? match[3] ?? match[4];
  return raw ? parseSeasonNumber(raw) : null;
}

/** "绝命毒师 S01" / "Breaking Bad Season 2" / "绝命毒师 第二季" → the show
 *  name plus its season. A bare "s01" has no show name, so it returns null. */
export function splitSeasonFolder(name: string): { title: string; season: number } | null {
  const trimmed = name.trim();
  const match = SEASON_SUFFIX_RE.exec(trimmed);
  if (!match) return null;
  const raw = match[1] ?? match[2] ?? match[3] ?? match[4];
  const season = raw ? parseSeasonNumber(raw) : null;
  const title = trimmed.slice(0, match.index).trim().replace(/[.\s_-]+$/, "");
  if (season === null || !title) return null;
  return { title, season };
}

const RELEASE_NOISE = /^(?:\d{3,4}p|[248]k|uhd|bluray|blu-?ray|web-?dl|webrip|web|hdtv|remux|x26[45]|h\.?26[45]|hevc|avc|10bit|8bit|hdr|dolby|dv|dts|aac|ac3|ddp?|atmos|中字|双语|国语|粤语|简中|繁中|内封|外挂|chs|cht)$/i;

/** The show/movie title a filename itself states: "绝命毒师.S01E02.1080p.mkv"
 *  → "绝命毒师", "绝世网红03.mkv" → "绝世网红". Episode, release and bracket
 *  noise is dropped so one folder can hold several shows. Returns "" when the
 *  filename is only an episode number ("01.mkv"), in which case the folder
 *  name is the only hint available. */
export function showTitleFromFileName(name: string): string {
  let stem = name.replace(/\.[^.]+$/, "");
  stem = stem.replace(/[\[【(（][^\]】)）]*[\]】)）]/g, " ");
  stem = stem.replace(/\bs\s*\d{1,2}\s*[._ -]*e\s*\d{1,3}\b/gi, " ");
  stem = stem.replace(/\b\d{1,2}\s*x\s*\d{1,3}\b/gi, " ");
  stem = stem.replace(/第\s*[\d一二三四五六七八九十]{1,3}\s*[集话]/g, " ");
  stem = stem.replace(/(?:^|[._ -])(?:ep|e)\s*[._ -]?\d{1,3}(?!\d)/gi, " ");
  stem = stem.replace(/[._+]+/g, " ").replace(/\s+/g, " ").trim();
  const tokens = stem.split(" ").filter((token) => token && !RELEASE_NOISE.test(token));
  while (tokens.length > 1 && /^\d{1,4}(?:v\d+)?$/.test(tokens[tokens.length - 1])) tokens.pop();
  const title = tokens.join(" ").trim();
  // "绝世网红01" keeps its number glued to the title.
  const cleaned = title.replace(/^(.*[^\d\s])\s*\d{1,3}$/u, "$1").replace(/[\s._-]+$/g, "").trim();
  // "01.mkv" / "03 1080p.mkv": nothing but an episode number, no title.
  return /^\d+$/.test(cleaned) ? "" : cleaned;
}

/** The show a folder belongs to: its own name, or the nearest ancestor that
 *  is not a bare season folder ("绝命毒师/s01" → 绝命毒师). */
export function seriesContextFor(names: string[]): { title: string; season: number | null } {
  for (let index = names.length - 1; index > 0; index -= 1) {
    const name = names[index] ?? "";
    if (seasonFolderNumber(name) !== null) continue;
    const split = splitSeasonFolder(name);
    if (split) return { title: split.title, season: split.season };
    return { title: name, season: null };
  }
  return { title: "", season: null };
}

/** Collapses a folder full of numbered episodes into one show card. Episodes
 *  across several `Sxx` values become season tabs. A lone numbered file is
 *  kept as a normal video so movie folders are not misclassified. */
export function groupSeriesList(
  items: MediaItem[],
  folderName: string,
  folderSeason: number | null = null,
): SeriesGroup[] {
  const videos = items.filter((item) => !item.isDirectory && isVideoFile(item.name) && !item.name.startsWith("."));
  // Bare numbers ("01.mkv") are episodes when the folder is a season folder or
  // when several of them form a sequence; a lone "红色警戒999.mp4" is a movie.
  const bareCount = videos.filter((item) => parseEpisodeNumber(item.name) === null && bareNumberSuffix(item.name)).length;
  const allowBare = folderSeason !== null || bareCount >= 2;
  const buckets = new Map<string, SeriesGroup>();
  const unnumbered = videos.filter((item) => parseEpisodeNumber(item.name, allowBare) === null);
  for (const item of videos) {
    const parsedNumber = parseEpisodeNumber(item.name, allowBare);
    const number = parsedNumber ?? (folderSeason !== null
      ? {
          season: folderSeason,
          episode: unnumbered.findIndex((entry) => entry.id === item.id) + 1,
        }
      : null);
    if (!number) continue;
    // "01.mkv" inside a "s02" folder is season 2: the filename does not
    // repeat the season that the folder already states.
    const carriesSeason = /s\s*\d{1,2}\s*[._ -]*e\s*\d{1,3}|\d{1,2}\s*x\s*\d{1,3}/i.test(item.name);
    const season = folderSeason !== null && !carriesSeason ? folderSeason : number.season;
    // The show is whatever the filename says, so one folder can hold several
    // shows and each gets its own poster instead of one folder-wide guess.
    const title = showTitleFromFileName(item.name) || folderName || "TV Show";
    const key = title.toLowerCase();
    let group = buckets.get(key);
    if (!group) {
      group = { title, seasons: [], episodes: [] };
      buckets.set(key, group);
    }
    group.episodes.push({ item, season, episode: number.episode });
  }
  const groups: SeriesGroup[] = [];
  for (const group of buckets.values()) {
    if (group.episodes.length < 2) continue;
    group.episodes.sort((left, right) =>
      left.season - right.season
      || left.episode - right.episode
      || naturalCompare(left.item.name, right.item.name));
    group.seasons = [...new Set(group.episodes.map((entry) => entry.season))].sort((a, b) => a - b);
    groups.push(group);
  }
  groups.sort((left, right) => naturalCompare(left.title, right.title));
  return groups;
}

/** Episodes of one show inside a folder, without the "at least two episodes"
 *  grouping threshold: a single-episode folder still opens as a show. */
export function episodesForShow(
  items: MediaItem[],
  wantedTitle: string,
  folderSeason: number | null,
): SeriesGroup | null {
  const videos = items.filter(
    (item) => !item.isDirectory && isVideoFile(item.name) && !item.name.startsWith("."),
  );
  const bareCount = videos.filter((item) => parseEpisodeNumber(item.name) === null && bareNumberSuffix(item.name)).length;
  const allowBare = folderSeason !== null || bareCount >= 2;
  // Irregular names inside a season folder are still episodes: number them by
  // natural order instead of dropping them as movies.
  const unnumbered = videos.filter((item) => parseEpisodeNumber(item.name, allowBare) === null);
  const parsed = videos
    .map((item) => {
      const number = parseEpisodeNumber(item.name, allowBare);
      if (!number) {
        if (folderSeason === null) return null;
        const ordered = [...unnumbered].sort((left, right) => naturalCompare(left.name, right.name));
        const index = ordered.findIndex((entry) => entry.id === item.id);
        const title = showTitleFromFileName(item.name) || wantedTitle;
        return { item, season: folderSeason, episode: index + 1, title };
      }
      const carriesSeason = /s\s*\d{1,2}\s*[._ -]*e\s*\d{1,3}|\d{1,2}\s*x\s*\d{1,3}/i.test(item.name);
      const season = folderSeason !== null && !carriesSeason ? folderSeason : number.season;
      const title = showTitleFromFileName(item.name) || wantedTitle;
      return { item, season, episode: number.episode, title };
    })
    .filter((entry): entry is { item: MediaItem; season: number; episode: number; title: string } => entry !== null);
  if (parsed.length === 0) return null;

  const wanted = wantedTitle.trim().toLowerCase();
  const matching = parsed.filter((entry) => entry.title.trim().toLowerCase() === wanted);
  // One show in this folder: whatever its title spelling, take it all.
  const titles = new Set(parsed.map((entry) => entry.title.trim().toLowerCase()));
  const chosen = matching.length > 0 ? matching : titles.size === 1 ? parsed : [];
  if (chosen.length === 0) return null;

  chosen.sort((left, right) =>
    left.season - right.season
    || left.episode - right.episode
    || naturalCompare(left.item.name, right.item.name));
  return {
    title: wantedTitle,
    seasons: [...new Set(chosen.map((entry) => entry.season))].sort((a, b) => a - b),
    episodes: chosen.map(({ item, season, episode }) => ({ item, season, episode })),
  };
}

/** Single-group convenience wrapper (the first show found in the folder). */
export function groupSeries(
  items: MediaItem[],
  folderName: string,
  folderSeason: number | null = null,
): SeriesGroup | null {
  return groupSeriesList(items, folderName, folderSeason)[0] ?? null;
}

export function episodeLabel(entry: { season: number; episode: number }): string {
  return `S${String(entry.season).padStart(2, "0")}E${String(entry.episode).padStart(2, "0")}`;
}
