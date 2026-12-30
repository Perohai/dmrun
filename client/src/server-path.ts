let serverBaseOverride = '';

/** Override the base URL for `serverPath()` (e.g. during cross-origin replay playback). */
export function setServerBase(base?: string | null): void {
  const trimmed = (base ?? '').trim();
  if (!trimmed) {
    serverBaseOverride = '';
    return;
  }
  try {
    const parsed = new URL(trimmed);
    if ((parsed.protocol !== 'http:' && parsed.protocol !== 'https:') || parsed.username || parsed.password) {
      serverBaseOverride = '';
      return;
    }
    const cleanPath = parsed.pathname === '/' ? '' : parsed.pathname.replace(/\/+$/, '');
    serverBaseOverride = `${parsed.origin}${cleanPath}`;
  } catch {
    serverBaseOverride = '';
  }
}

export function getServerBase(): string {
  return serverBaseOverride;
}

// The reverse proxy may mount the whole client under a directory such as /ss13/.
export function serverPath(path: string): string {
  const suffix = path.startsWith('/') ? path.slice(1) : path;
  if (serverBaseOverride) {
    return `${serverBaseOverride}/${suffix}`;
  }
  const page = typeof location === 'undefined' ? '/' : location.pathname || '/';
  return page.slice(0, page.lastIndexOf('/') + 1).replace(/\/{2,}/g, '/') + suffix;
}

/** DM preserves literal spellings such as icons/./tiles.dmi in game state. */
export function resourceKey(path: string): string {
  return path.split('/').filter(part => part && part !== '.').join('/');
}
