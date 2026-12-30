import { stat } from 'node:fs/promises'
import { run } from './utils.ts'

const FFPROBE = process.env.FFPROBE ?? 'ffprobe'
const CACHE_LIMIT = 4096

export type FileTags = Record<string, string>

type CacheEntry = { fingerprint: string; tags: FileTags }
const cache = new Map<string, CacheEntry>()
const inFlight = new Map<string, Promise<FileTags>>()

/** Changes whenever a new attribute result is cached. */
let cacheRevision = 0
export function getAttributeRevision(): number {
  return cacheRevision
}

export async function fingerprint(filePath: string): Promise<string | undefined> {
  try {
    const info = await stat(filePath)
    return `${info.size}:${info.mtimeMs}:${info.ctimeMs}`
  } catch {
    return undefined
  }
}

function trimCache(): void {
  while (cache.size > CACHE_LIMIT) {
    const oldest = cache.keys().next().value
    if (oldest === undefined) return
    cache.delete(oldest)
  }
}

/** Returns only already-cached tags; never probes or stats the file. */
export function cachedTags(filePath: string): FileTags | undefined {
  return cache.get(filePath)?.tags
}

export function setCachedTags(filePath: string, tags: FileTags, key?: string): void {
  const fingerprintKey = key ?? cache.get(filePath)?.fingerprint
  if (!fingerprintKey) return
  const existing = cache.get(filePath)
  const merged = existing?.fingerprint === fingerprintKey
    ? { ...existing.tags, ...tags }
    : tags
  cache.delete(filePath)
  cache.set(filePath, { fingerprint: fingerprintKey, tags: merged })
  cacheRevision++
  trimCache()
}

export function invalidateTags(filePath: string): void {
  cache.delete(filePath)
}

/** Record `burned=1` for a freshly written file under its current fingerprint. */
export async function markBurned(filePath: string): Promise<void> {
  const key = await fingerprint(filePath)
  if (key === undefined) {
    invalidateTags(filePath)
    return
  }
  setCachedTags(filePath, { burned: '1' }, key)
}

/** Drop cached attributes for files that no longer exist in the index. */
export function pruneTags(keep: ReadonlySet<string>): void {
  let changed = false
  for (const filePath of cache.keys()) {
    if (!keep.has(filePath)) {
      cache.delete(filePath)
      changed = true
    }
  }
  if (changed) cacheRevision++
}

async function probeTags(filePath: string): Promise<FileTags> {
  try {
    const stdout = await run(FFPROBE, [
      '-v',
      'quiet',
      '-print_format',
      'json',
      '-show_format',
      filePath,
    ])
    const tags = JSON.parse(stdout)?.format?.tags
    return tags && typeof tags === 'object' ? tags : {}
  } catch {
    return {}
  }
}

/**
 * Read format tags once per file fingerprint. Results are shared by the
 * convert, trim, and concat views and by overlay/concatenation jobs.
 */
export async function getFileTags(filePath: string): Promise<FileTags> {
  const key = await fingerprint(filePath)
  if (key === undefined) return {}

  const existing = cache.get(filePath)
  if (existing?.fingerprint === key) return existing.tags

  let pending = inFlight.get(filePath)
  if (!pending) {
    pending = probeTags(filePath)
      .then((tags) => {
        setCachedTags(filePath, tags, key)
        return tags
      })
      .finally(() => inFlight.delete(filePath))
    inFlight.set(filePath, pending)
  }
  return pending
}

/** True when a file already carries a burned date overlay. */
export async function hasBurnedOverlay(filePath: string): Promise<boolean> {
  const tags = await getFileTags(filePath)
  return tags.burned === '1' || tags.overlayed === '1'
}

/** True when a file has the `burned=1` metadata tag checked by concatenation. */
export async function hasBurnedMetadata(filePath: string): Promise<boolean> {
  const tags = await getFileTags(filePath)
  return tags.burned === '1'
}

/** Cached-only check used by high-frequency status rendering. */
export function cachedBurnedOverlay(filePath: string): boolean {
  const tags = cachedTags(filePath)
  return tags?.burned === '1' || tags?.overlayed === '1'
}
