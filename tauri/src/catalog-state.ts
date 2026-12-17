// One catalog entry produced by the bounded server scan (`library_scan`).
// "show" entries open an episode list; "movie" entries play directly.

export interface CatalogEntry {
  kind: "show" | "movie" | string;
  serverId: string;
  /** Address of the server at scan time; ids can change when re-added. */
  serverBaseUrl: string;
  /** Name did not follow a convention: hidden from the home wall. */
  unmatched?: boolean;
  /** Folder that holds the media. */
  path: string;
  title: string;
  itemId: string;
  itemName: string;
  episodes: number;
  seasons: number;
  /** Lowest season covered (1 when nothing says otherwise). */
  season: number;
  year: string | null;
  updatedAt: number;
}