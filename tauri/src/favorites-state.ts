// Favorites ("收藏夹"): folders pinned from the browser. A favorite keeps the
// breadcrumb trail it was pinned from, so opening it reproduces the manual
// navigation exactly instead of jumping to a bare path.

export interface FavoriteCrumb {
  path: string;
  name: string;
}

export interface Favorite {
  id: number;
  serverId: string;
  serverName: string;
  path: string;
  name: string;
  trail: FavoriteCrumb[];
  createdAt: number;
}