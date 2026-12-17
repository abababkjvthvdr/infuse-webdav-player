// User-edited card metadata ("edit metadata", like Infuse). Stored by the
// Rust `metadata_*` commands in `<app data>/metadata.json`; keys are stable
// per server + item so a corrected poster survives folder refreshes.

export interface MetaOverride {
  title?: string | null;
  year?: string | null;
  overview?: string | null;
  /** A data URL (uploaded image) or a remote image URL. */
  poster?: string | null;
}

/** One TMDB search hit rendered in the metadata picker. */
export interface TmdbCandidate {
  id: number;
  mediaType: string;
  title: string;
  originalTitle: string;
  year: string;
  overview: string;
  posterPath: string;
}

export const tmdbImageUrl = (posterPath: string, size = "w185"): string =>
  posterPath ? `https://image.tmdb.org/t/p/${size}${posterPath}` : "";

export function hasOverride(meta: MetaOverride | null | undefined): meta is MetaOverride {
  return Boolean(meta && (meta.title || meta.poster || meta.overview || meta.year));
}

export function itemMetaKey(serverId: string, itemId: string): string {
  return `item|${serverId}|${itemId}`;
}

/** Keyed by the title derived from filenames (stable), not the displayed
 *  title, so overwriting the title keeps the same override row. */
export function seriesMetaKey(serverId: string, folderPath: string, derivedTitle: string): string {
  return `series|${serverId}|${folderPath}|${derivedTitle.toLowerCase()}`;
}
const MEDIA_EXTENSION = /\.(?:mkv|mp4|m4v|avi|mov|wmv|flv|webm|ts|m2ts|mts|mpg|mpeg|rmvb|rm|ogv|3gp|asf|vob|divx)$/i;

/** A poster search needs the show/movie name, never "七宗罪.mkv". */
export function titleWithoutExtension(name: string): string {
  return name.replace(MEDIA_EXTENSION, "").trim();
}
