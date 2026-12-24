import { existsSync } from 'node:fs'
import { readdir, rm, stat } from 'node:fs/promises'
import path from 'node:path'
import { Logger } from 'tslog';
import { run } from './utils.ts';

const log = new Logger({ name: 'burn-overlay' });

const OVERLAY_DIR = path.join(import.meta.dirname, 'rust-overlay')
const RUST_OVERLAY =
  process.env.RUST_OVERLAY ?? path.join(OVERLAY_DIR, 'target', 'release', 'video-date-overlay')

type BurnedCacheEntry = { key: string; value: boolean }
const burnedCache = new Map<string, BurnedCacheEntry>()
const BURNED_CACHE_LIMIT = 2048

function fileFingerprint(info: { size: number; mtimeMs: number; ctimeMs: number }): string {
  return `${info.size}:${info.mtimeMs}:${info.ctimeMs}`
}

function trimBurnedCache(): void {
  while (burnedCache.size > BURNED_CACHE_LIMIT) {
    const oldest = burnedCache.keys().next().value
    if (oldest === undefined) return
    burnedCache.delete(oldest)
  }
}

async function rememberBurned(filePath: string, value: boolean): Promise<void> {
  try {
    const info = await stat(filePath)
    burnedCache.set(filePath, { key: fileFingerprint(info), value })
    trimBurnedCache()
  } catch {
    // The file may have been removed; there is nothing to cache.
  }
}

function escapeRegExp(value: string): string {
  return value.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
}

/** Remove the Rust binary's `<stem>.<pid>.partial.<ext> temp file after a kill. */
async function removeOverlayPartials(filePath: string): Promise<void> {
  const { dir, name, ext } = path.parse(filePath)
  const extension = ext.replace(/^\./, '')
  if (!extension) return

  const pattern = new RegExp(
    `^\\.${escapeRegExp(name)}\\.\\d+\\.partial\\.${escapeRegExp(extension)}$`,
  )

  try {
    const entries = await readdir(dir)
    await Promise.all(
      entries
        .filter((entry) => pattern.test(entry))
        .map((entry) => rm(path.join(dir, entry), { force: true }).catch(() => {})),
    )
  } catch {
    // The directory may be gone already; nothing left to clean up.
  }
}

export async function burnOverlay(filePath: string, signal?: AbortSignal): Promise<void> {
  log.info('burn overlay', filePath)
  if (!filePath.toLowerCase().endsWith('.mp4')) return;

  const file = path.basename(filePath);

  if (await hasBurnedOverlay(filePath)) {
    log.info(`already burned, skipping`, filePath)
    return
  }

  if (!existsSync(RUST_OVERLAY)) {
    throw new Error(
      `missing ${RUST_OVERLAY}; build it with "cargo build --release" in ${OVERLAY_DIR}`,
    )
  }

  log.info('Burning overlay', filePath)

  try {
    await run(RUST_OVERLAY, ['--in-place', '--quiet', filePath], signal)
    await rememberBurned(filePath, true)
  } catch (error) {
    // A killed Rust process cannot run its own cleanup, so remove its temp file.
    await removeOverlayPartials(filePath)
    throw error
  }

  log.info(`Burned overlay: ${file}`)
}

/** True when a file already carries a burned date overlay. */
export async function hasBurnedOverlay(filePath: string): Promise<boolean> {
  let info
  try {
    info = await stat(filePath)
  } catch {
    return false
  }

  const key = fileFingerprint(info)
  const cached = burnedCache.get(filePath)
  if (cached?.key === key) {
    // Refresh insertion order so trimming evicts the least recently seen entry.
    burnedCache.delete(filePath)
    burnedCache.set(filePath, cached)
    return cached.value
  }

  const value = await probeBurnedOverlay(filePath)
  burnedCache.set(filePath, { key, value })
  trimBurnedCache()
  return value
}

async function probeBurnedOverlay(filePath: string): Promise<boolean> {
  try {
    const stdout = await run(process.env.FFPROBE ?? 'ffprobe', [
      '-v',
      'quiet',
      '-print_format',
      'json',
      '-show_format',
      filePath,
    ])

    const tags = JSON.parse(stdout)?.format?.tags ?? {}
    return tags['burned'] === '1' || tags['overlayed'] === '1'
  } catch {
    return false
  }
}
