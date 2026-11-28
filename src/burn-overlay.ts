import { existsSync } from 'node:fs'
import { mkdtemp, readdir, rename, rm, stat, writeFile } from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { Logger } from 'tslog';
import { run } from './utils.ts';

let log = new Logger({ name: 'burn-overlay' });

const FFMPEG = process.env.FFMPEG ?? 'ffmpeg'
const FFPROBE = process.env.FFPROBE ?? 'ffprobe'
export const FONT = path.join(import.meta.dirname, 'B612Mono-Regular.ttf')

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

export async function burnOverlay(
  filePath: string,
  signal?: AbortSignal,
): Promise<void> {
  if (!filePath.toLowerCase().endsWith('.mp4')) return;

  const dir = path.dirname(filePath);
  const file = path.basename(filePath);

  if (await hasBurnedOverlay(filePath)) {
    log.info(`already burned, skipping`, filePath)
    return
  }

  const label = await getCreationTime(filePath)
  const workingPath = path.join(dir, `.${file}.in_progress.mp4`)
  const tmpDir = await mkdtemp(path.join(os.tmpdir(), 'filename-overlay-'))
  const textFile = path.join(tmpDir, 'label.txt')

  log.info('burning', file, label)

  try {
    await writeFile(textFile, label, 'utf8')

    const filter =
      `drawtext=fontfile=${escapeFilterValue(FONT)}` +
      `:textfile=${escapeFilterValue(textFile)}` +
      ':x=w/48:y=h/48:fontsize=sqrt(w*w+h*h)/42' +
      ':fontcolor=white'

    await run(FFMPEG, [
      '-hide_banner',
      '-loglevel',
      'error',
      '-y',
      '-i',
      filePath,
      '-map_metadata',
      '0',
      '-metadata',
      'burned=1',
      '-movflags',
      'use_metadata_tags',
      '-vf',
      filter,
      '-c:v',
      'libx264',
      '-crf',
      '18',
      '-preset',
      'fast',
      '-c:a',
      'copy',
      workingPath,
    ], signal)

    await rm(filePath)
    await rename(workingPath, filePath)
    await rememberBurned(filePath, true)
  } catch (error) {
    await rm(workingPath, { force: true }).catch(() => {})
    throw error;
  } finally {
    await rm(tmpDir, { recursive: true, force: true }).catch(() => {})
  }
}

function overlayArgs(): string[] {
  const args: string[] = []
  const add = (name: string, value: string | undefined) => {
    if (value !== undefined && value !== '') args.push(name, value)
  }

  add('--encoder', process.env.OVERLAY_ENCODER)
  add('--preset', process.env.OVERLAY_PRESET)
  add('--crf', process.env.OVERLAY_CRF)
  add('--threads', process.env.OVERLAY_THREADS)
  add('--encoder-threads', process.env.OVERLAY_ENCODER_THREADS)
  add('--bpp', process.env.OVERLAY_BPP)
  return args
}

export async function burnOverlayRust(filePath: string, signal?: AbortSignal): Promise<void> {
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

  log.info('Burning overlay (rust)', filePath)

  try {
    await run(RUST_OVERLAY, ['--in-place', '--quiet', ...overlayArgs(), filePath], signal)
    await rememberBurned(filePath, true)
  } catch (error) {
    // A killed Rust process cannot run its own cleanup, so remove its temp file.
    await removeOverlayPartials(filePath)
    throw error
  }

  log.info(`Burned overlay: ${file}`)
}


async function getCreationTime(filePath: string): Promise<string> {
  // 2025-01-21_19-50-09
  let date = path.basename(filePath).split('_')[0];
  let [year, month, day] = date.split('-');
  return `${parseInt(month)}/${parseInt(day)}/${parseInt(year)}`
}

/** True when a file already carries an overlay, including concatenated files. */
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
    const stdout = await run(FFPROBE, [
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

function escapeFilterValue(value: string): string {
  return value.replace(/\\/g, '\\\\').replace(/:/g, '\\:').replace(/'/g, "\\'")
}
