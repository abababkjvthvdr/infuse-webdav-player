// "Edit metadata" dialog: fix a wrong poster/title the way Infuse does it —
// search TMDB, pick the right entry, or drop in your own image.

import { useCallback, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";

import { useI18n } from "../i18n";
import {
  titleWithoutExtension,
  tmdbImageUrl,
  type MetaOverride,
  type TmdbCandidate,
} from "../metadata-state";

export interface MetadataSheetProps {
  /** Current automatic title, used to prefill the search. */
  title: string;
  override: MetaOverride | null;
  onClose: () => void;
  /** Persist the override (or clear it when `meta` is null). */
  onSave: (meta: MetaOverride | null) => Promise<void>;
}

const MAX_UPLOAD_BYTES = 6 * 1024 * 1024;

export default function MetadataSheet({ title, override, onClose, onSave }: MetadataSheetProps) {
  const { t } = useI18n();
  const cleanTitle = titleWithoutExtension(title);
  const [name, setName] = useState(override?.title ?? cleanTitle);
  const [year, setYear] = useState(override?.year ?? "");
  const [overview, setOverview] = useState(override?.overview ?? "");
  const [poster, setPoster] = useState<string | null>(override?.poster ?? null);
  const [query, setQuery] = useState(override?.title ?? cleanTitle);
  const [results, setResults] = useState<TmdbCandidate[]>([]);
  const [searching, setSearching] = useState(false);
  const [searched, setSearched] = useState(false);
  const [picked, setPicked] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const fileRef = useRef<HTMLInputElement>(null);

  const search = useCallback(async (text: string) => {
    const trimmed = text.trim();
    if (!trimmed) return;
    setSearching(true);
    setError(null);
    try {
      const found = await invoke<TmdbCandidate[]>("tmdb_search", { query: trimmed });
      setResults(found);
      setSearched(true);
    } catch {
      setResults([]);
      setSearched(true);
    } finally {
      setSearching(false);
    }
  }, []);

  const chooseCandidate = useCallback(async (candidate: TmdbCandidate) => {
    setPicked(candidate.posterPath);
    if (candidate.title) setName(candidate.title);
    setYear(candidate.year ?? "");
    setOverview(candidate.overview ?? "");
    if (!candidate.posterPath) return;
    try {
      const data = await invoke<string | null>("tmdb_poster_data", { posterPath: candidate.posterPath });
      setPoster(data ?? tmdbImageUrl(candidate.posterPath, "w342"));
    } catch {
      setPoster(tmdbImageUrl(candidate.posterPath, "w342"));
    }
  }, []);

  const uploadImage = useCallback((file: File | null) => {
    if (!file) return;
    if (file.size > MAX_UPLOAD_BYTES) {
      setError(t("metadata.upload.too.large"));
      return;
    }
    const reader = new FileReader();
    reader.onload = () => {
      const value = typeof reader.result === "string" ? reader.result : null;
      if (value) setPoster(value);
      setError(null);
    };
    reader.readAsDataURL(file);
  }, [t]);

  const save = useCallback(async () => {
    setBusy(true);
    setError(null);
    try {
      const meta: MetaOverride = {
        title: name.trim() || null,
        year: year.trim() || null,
        overview: overview.trim() || null,
        poster,
      };
      const empty = !meta.title && !meta.year && !meta.poster && !meta.overview;
      await onSave(empty ? null : meta);
      onClose();
    } catch (failure) {
      setError(failure instanceof Error ? failure.message : String(failure));
    } finally {
      setBusy(false);
    }
  }, [name, year, overview, poster, onSave, onClose]);

  const reset = useCallback(async () => {
    setBusy(true);
    try {
      await onSave(null);
      onClose();
    } catch (failure) {
      setError(failure instanceof Error ? failure.message : String(failure));
    } finally {
      setBusy(false);
    }
  }, [onSave, onClose]);

  return (
    <div className="lib-modal-backdrop" onMouseDown={(event) => { if (event.target === event.currentTarget) onClose(); }}>
      <section className="lib-modal lib-meta-modal" role="dialog" aria-modal="true" aria-label={t("metadata.edit")}>
        <div className="lib-meta-head">
          <div>
            <span className="lib-eyebrow">{t("metadata.edit")}</span>
            <h2>{t("metadata.heading")}</h2>
          </div>
          <button type="button" className="lib-round-button" onClick={onClose} title={t("library.cancel")}>×</button>
        </div>

        <div className="lib-meta-body">
          <div className="lib-meta-poster">
            {poster ? (
              <img src={poster} alt="" className="lib-meta-poster-img" />
            ) : (
              <div className="lib-meta-poster-empty">{t("metadata.poster.none")}</div>
            )}
            <div className="lib-meta-poster-actions">
              <button type="button" className="lib-button ghost small" onClick={() => fileRef.current?.click()}>
                {t("metadata.poster.file")}
              </button>
              {poster && (
                <button type="button" className="lib-button ghost small" onClick={() => setPoster(null)}>
                  {t("metadata.poster.clear")}
                </button>
              )}
            </div>
            <input
              ref={fileRef}
              type="file"
              accept="image/*"
              className="lib-meta-file"
              onChange={(event) => uploadImage(event.target.files?.[0] ?? null)}
            />
          </div>

          <div className="lib-meta-fields">
            <label className="lib-meta-field">
              <span>{t("metadata.name")}</span>
              <input
                className="lib-select wide"
                value={name}
                onChange={(event) => setName(event.target.value)}
                placeholder={t("metadata.name.placeholder")}
              />
            </label>
            <label className="lib-meta-field">
              <span>{t("metadata.year")}</span>
              <input
                className="lib-select wide"
                value={year}
                onChange={(event) => setYear(event.target.value)}
                placeholder="2024"
                inputMode="numeric"
              />
            </label>

            <div className="lib-meta-search">
              <input
                className="lib-select wide"
                value={query}
                onChange={(event) => setQuery(event.target.value)}
                onKeyDown={(event) => { if (event.key === "Enter") void search(query); }}
                placeholder={t("metadata.search.placeholder")}
              />
              <button type="button" className="lib-button accent small" onClick={() => void search(query)} disabled={searching}>
                {searching ? t("metadata.searching") : t("metadata.search")}
              </button>
            </div>

            {error && <p className="lib-meta-error">{error}</p>}

            {searched && results.length === 0 && !searching && (
              <p className="lib-muted">{t("metadata.search.empty")}</p>
            )}

            {results.length > 0 && (
              <div className="lib-meta-results" role="list">
                {results.map((candidate) => (
                  <button
                    key={`${candidate.mediaType}-${candidate.id}`}
                    type="button"
                    role="listitem"
                    className={`lib-meta-result ${picked === candidate.posterPath ? "active" : ""}`}
                    onClick={() => void chooseCandidate(candidate)}
                    title={candidate.title}
                  >
                    <img src={tmdbImageUrl(candidate.posterPath)} alt="" loading="lazy" />
                    <span className="lib-meta-result-title">{candidate.title}</span>
                    <span className="lib-meta-result-meta">
                      {candidate.mediaType === "tv" ? t("metadata.type.tv") : t("metadata.type.movie")}
                      {candidate.year ? ` · ${candidate.year}` : ""}
                    </span>
                  </button>
                ))}
              </div>
            )}
          </div>
        </div>

        <div className="lib-meta-foot">
          <button type="button" className="lib-button ghost" onClick={() => void reset()} disabled={busy}>
            {t("metadata.reset")}
          </button>
          <div className="lib-meta-foot-right">
            <button type="button" className="lib-button ghost" onClick={onClose} disabled={busy}>
              {t("library.cancel")}
            </button>
            <button type="button" className="lib-button accent" onClick={() => void save()} disabled={busy}>
              {busy ? t("metadata.saving") : t("metadata.save")}
            </button>
          </div>
        </div>
      </section>
    </div>
  );
}