import type { PlayerView } from "./player-state";

// Library data model (history + bookmarks) for the Phase 2 port of the mac
// HistoryBookmarksPanel. Pure types and formatters only — no Tauri imports —
// so the node test runner can compile this file directly like player-state.ts.

/** One playback history entry (mac PlaybackStore.HistoryEntry: path is the key). */
export interface HistoryEntry {
  path: string;
  title: string;
  duration: number;
  position: number;
  /** Unix seconds of the last play. */
  lastPlayedAt: number;
  playCount: number;
}

/** One bookmark for the current file (mac PlaybackStore.Bookmark). */
export interface Bookmark {
  id: number;
  path: string;
  /** Bookmark position in seconds. */
  time: number;
  title: string;
  /** Unix seconds of creation. */
  createdAt: number;
}

// mm:ss / h:mm:ss clock format shared with ChaptersPanel.formatTime.
export function formatClock(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds < 0) return "0:00";
  const total = Math.floor(seconds);
  const hours = Math.floor(total / 3600);
  const minutes = Math.floor((total % 3600) / 60);
  const secs = total % 60;
  if (hours > 0) return `${hours}:${String(minutes).padStart(2, "0")}:${String(secs).padStart(2, "0")}`;
  return `${minutes}:${String(secs).padStart(2, "0")}`;
}

// Local calendar date as YYYY-MM-DD (never the UTC-shifted ISO string).
function formatDate(unixSeconds: number): string {
  const date = new Date(unixSeconds * 1000);
  const year = date.getFullYear();
  const month = String(date.getMonth() + 1).padStart(2, "0");
  const day = String(date.getDate()).padStart(2, "0");
  return `${year}-${month}-${day}`;
}

/**
 * Abbreviated relative time like IINA/mac RelativeDateTimeFormatter:
 * "just now" (<60s), "5m ago" (<60m), "3h ago" (<24h), "2d ago" (<7d),
 * then YYYY-MM-DD. Clock skew (future timestamps) reads as "just now".
 */
export function formatRelativeTime(unixSeconds: number, now: number): string {
  if (!Number.isFinite(unixSeconds) || !Number.isFinite(now)) return "";
  const elapsed = Math.floor(now - unixSeconds);
  if (elapsed < 60) return "just now";
  if (elapsed < 3600) return `${Math.floor(elapsed / 60)}m ago`;
  if (elapsed < 86400) return `${Math.floor(elapsed / 3600)}h ago`;
  if (elapsed < 604800) return `${Math.floor(elapsed / 86400)}d ago`;
  return formatDate(unixSeconds);
}

/** Fraction watched, clamped to 0..1; unknown duration reads as 0. */
export function historyProgress(entry: HistoryEntry): number {
  if (!Number.isFinite(entry.duration) || entry.duration <= 0) return 0;
  if (!Number.isFinite(entry.position) || entry.position <= 0) return 0;
  return Math.min(entry.position / entry.duration, 1);
}

/** The 95% rule: at or past 95% the next open starts from the beginning. */
export function isCompleted(entry: HistoryEntry): boolean {
  return historyProgress(entry) >= 0.95;
}

/** Resume point: zero for finished media, otherwise the saved position. */
export function resumePosition(entry: HistoryEntry): number {
  return isCompleted(entry) ? 0 : Math.max(0, entry.position || 0);
}

/** History row subtitle: "12:34 / 1:23:45 · 5m ago". */
export function formatHistorySubtitle(entry: HistoryEntry, now: number): string {
  const position = formatClock(entry.position);
  const duration = entry.duration > 0 ? formatClock(entry.duration) : "--:--";
  return `${position} / ${duration} · ${formatRelativeTime(entry.lastPlayedAt, now)}`;
}

export function formatBookmarkTime(seconds: number): string {
  return formatClock(seconds);
}

/** Human title for a playback row. mpv's media-title can be the full URL for
 *  network streams; prefer the filename in that case so history never shows a
 *  signed/credential-bearing address. */
export function mediaDisplayTitle(mediaTitle: string, fileName: string, mediaPath: string): string {
  if (mediaTitle && !mediaTitle.includes("://")) return mediaTitle;
  if (fileName && !fileName.includes("://")) return fileName;
  const clean = mediaPath.split(/[?#]/, 1)[0];
  return clean.split(/[\\/]/).filter(Boolean).pop() || mediaTitle || mediaPath;
}

/** Serializable writes produced once per load and at progress/end boundaries. */
export type HistoryWrite =
  | { command: "history_record"; args: { path: string; title: string } }
  | { command: "history_update"; args: { path: string; position: number; duration: number } };

/** Property notifications arrive separately: idle=false can precede path/title.
 * Keep the last valid position across start-file/EOF resets, and never use a
 * display filename as an identity. The caller executes writes in order. */
export class PlaybackHistoryTracker {
  private active: { key: string; path: string; title: string; position: number; duration: number } | null = null;
  private recordedKey: string | null = null;
  private lastSave = 0;

  accept(view: PlayerView, { ended = false, now = Date.now(), hasPosition = true }: {
    ended?: boolean; now?: number; hasPosition?: boolean;
  } = {}): HistoryWrite[] {
    const writes: HistoryWrite[] = [];
    const p = view.player;
    const key = `${view.generation}:${view.mediaEpoch}`;
    const playing = view.connected && !p.idle && !ended && !view.error && p.mediaPath !== "";
    if (this.active && (!playing || this.active.key !== key || this.active.path !== p.mediaPath)) {
      const { path, position, duration } = this.active;
      writes.push({ command: "history_update", args: { path, position, duration } });
      this.active = null;
    }
    if (playing) {
      if (!this.active) {
        this.active = { key, path: p.mediaPath, title: mediaDisplayTitle(p.mediaTitle, p.fileName, p.mediaPath),
          position: p.position, duration: p.duration };
        const identity = `${key}:${p.mediaPath}`;
        if (this.recordedKey !== identity) {
          this.recordedKey = identity;
          writes.push({ command: "history_record", args: { path: p.mediaPath, title: this.active.title } });
        }
        this.lastSave = now;
      }
      if (hasPosition) this.active.position = p.position;
      this.active.duration = Math.max(this.active.duration, p.duration);
      if (now - this.lastSave >= 5000) {
        const { path, position, duration } = this.active;
        writes.push({ command: "history_update", args: { path, position, duration } });
        this.lastSave = now;
      }
    }
    return writes;
  }
}
