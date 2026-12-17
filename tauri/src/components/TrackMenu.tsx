// Audio/subtitle track picker popup modeled on IINA's SidebarTrackSelector:
// an "Off" row, one row per track (title/lang, "Track N" fallback), the
// current selection marked. Selection goes through props; the parent issues
// set_property aid/sid (null → "no").

import { useEffect, useRef } from "react";
import type { Track } from "../player-state";
import { useI18n } from "../i18n";

export interface TrackMenuProps {
  kind: "audio" | "sub";
  tracks: Track[];
  currentId: number | null;
  onSelect: (track: { id: number; title: string | null; index: number } | null) => void;
  onClose: () => void;
}

const LANGUAGE_NAMES: Record<string, string> = {
  zho: "中文", chi: "中文", zh: "中文",
  "zh-hans": "简体中文", "zh-cn": "简体中文", "zh-sg": "简体中文",
  "zh-hant": "繁體中文", "zh-tw": "繁體中文", "zh-hk": "繁體中文",
  eng: "English", en: "English",
  jpn: "日本語", ja: "日本語",
  kor: "한국어", ko: "한국어",
  fra: "Français", fre: "Français", fr: "Français",
  deu: "Deutsch", ger: "Deutsch", de: "Deutsch",
  spa: "Español", es: "Español",
  rus: "Русский", ru: "Русский",
  ita: "Italiano", it: "Italiano",
  por: "Português", pt: "Português",
  tha: "ไทย", th: "ไทย",
};

function isBitmap(codec: string | null | undefined): boolean {
  if (!codec) return false;
  return /pgs|dvd_sub|dvb_sub|xsub|vobsub/i.test(codec);
}

function trackLabel(track: Track, index: number, duplicate: number): string {
  const language = track.lang ? LANGUAGE_NAMES[track.lang.toLowerCase()] ?? track.lang : "";
  let name = track.title?.trim() || language || `字幕 ${index + 1}`;
  if (!track.title?.trim() && language && duplicate > 1) {
    name = `${language} ${duplicate}`;
  }
  if (isBitmap(track.codec)) {
    return `${name}（图形字幕）`;
  }
  return name;
}

export default function TrackMenu({ kind, tracks, currentId, onSelect, onClose }: TrackMenuProps) {
  const { t } = useI18n();
  const rootRef = useRef<HTMLDivElement>(null);

  const relevant = tracks.filter((track) => track.type === kind);

  // Escape / outside-click dismissal, same capture pattern as VideoSettingsMenu.
  useEffect(() => {
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.stopPropagation();
        onClose();
      }
    };
    const handlePointerDown = (event: MouseEvent | TouchEvent) => {
      const root = rootRef.current;
      if (root && event.target instanceof Node && !root.contains(event.target)) {
        onClose();
      }
    };
    document.addEventListener("keydown", handleKeyDown, true);
    document.addEventListener("mousedown", handlePointerDown, true);
    return () => {
      document.removeEventListener("keydown", handleKeyDown, true);
      document.removeEventListener("mousedown", handlePointerDown, true);
    };
  }, [onClose]);

  return (
    <div
      ref={rootRef}
      className="tm-menu"
      role="menu"
      aria-label={kind === "audio" ? t("panel.tracks.audio") : t("panel.tracks.subtitle")}
    >
      {kind === "sub" && tracks.length === 0 && (
        <p className="tm-empty">{t("panel.tracks.none")}</p>
      )}
      <button
        type="button"
        className={`tm-row ${currentId === null ? "selected" : ""}`}
        role="menuitemradio"
        aria-checked={currentId === null}
        onClick={() => { onSelect(null); onClose(); }}
      >
        <span className="tm-label">{t("panel.tracks.off")}</span>
        <span className="tm-check" aria-hidden="true">
          {currentId === null && (
            <svg viewBox="0 0 24 24"><path d="M5 12.5 L10 17.5 L19 7" fill="none"
              stroke="currentColor" strokeWidth="2.5" strokeLinecap="round" strokeLinejoin="round" /></svg>
          )}
        </span>
      </button>

      {relevant.map((track, index) => (
        <button
          key={`${track.type}-${track.id}`}
          type="button"
          className={`tm-row ${currentId === track.id ? "selected" : ""}`}
          role="menuitemradio"
          aria-checked={currentId === track.id}
          onClick={() => {
            onSelect({ id: track.id, title: track.title, index: relevant.indexOf(track) });
            onClose();
          }}
        >
          <span className="tm-label">
          {trackLabel(
            track,
            index,
            relevant
              .filter((entry) => entry.lang === track.lang)
              .findIndex((entry) => entry.id === track.id) + 1,
          )}
        </span>
          <span className="tm-check" aria-hidden="true">
            {currentId === track.id && (
              <svg viewBox="0 0 24 24"><path d="M5 12.5 L10 17.5 L19 7" fill="none"
                stroke="currentColor" strokeWidth="2.5" strokeLinecap="round" strokeLinejoin="round" /></svg>
            )}
          </span>
        </button>
      ))}
    </div>
  );
}
