import { readdir, rename, rm } from 'node:fs/promises'
import path from 'node:path'
import { Logger } from 'tslog'
import { hasBurnedOverlay } from './burn-overlay.ts'
import { existsSync } from 'node:fs'
import { run } from './utils.ts'

const log = new Logger({ name: 'concatenate' })

const FFMPEG = process.env.FFMPEG ?? 'ffmpeg'
const CONCAT_DIR = path.join(import.meta.dirname, 'concatenator')
const VIDEO_CONCAT =
  process.env.VIDEO_CONCAT ?? path.join(CONCAT_DIR, 'target', 'release', 'video-concat')

const DATED_FILE = /(^|\D)(\d{4})-(\d{2})-(\d{2})/
const PROBE_CONCURRENCY = 8

async function mapWithConcurrency<T, R>(
  items: readonly T[],
  limit: number,
  fn: (item: T) => Promise<R>,
): Promise<R[]> {
  const results = new Array<R>(items.length)
  let next = 0

  const workers = Array.from({ length: Math.min(limit, items.length) }, async () => {
    while (true) {
      const index = next++
      if (index >= items.length) return
      results[index] = await fn(items[index]!)
    }
  })

  await Promise.all(workers)
  return results
}

/** Years with at least one already-overlaid clip, in chronological order. */
export async function findOverlaidYears(dir: string): Promise<string[]> {
  const clips = await findOverlaidClips(dir)
  const years = [...clips.keys()].sort()
  log.info('found overlaid years', { dir, years, yearCounts: Object.fromEntries([...clips.entries()].map(([year, files]) => [year, files.length])) })
  return years
}

/** Concatenate every overlaid clip from `year` into `<dir>/<year>.mp4`. */
export async function concatenateYear(dir: string, year: string): Promise<void> {
  log.info(`starting concatenation`, { dir, year, videoConcat: VIDEO_CONCAT, ffmpeg: FFMPEG })

  const clips = (await findOverlaidClips(dir)).get(year) ?? []
  log.info(`found clips for year`, { year, count: clips.length })
  if (clips.length === 0) throw new Error(`no overlaid clips found for ${year}`)

  if (!existsSync(VIDEO_CONCAT)) {
    const message = `missing ${VIDEO_CONCAT}; build it with "cargo build --release" in ${CONCAT_DIR}`
    log.error(message)
    throw new Error(message)
  }

  const output = path.join(dir, `${year}.mp4`)
  const concatPath = path.join(dir, `.${year}.mp4.concatenating.partial.mp4`)
  const taggedPath = path.join(dir, `.${year}.mp4.overlaid.partial.mp4`)

  log.info(`concatenating ${clips.length} clips for ${year}`, { output, concatPath, taggedPath })
  log.debug('clip list', clips)

  try {
    log.info('running video-concat', { command: VIDEO_CONCAT, args: ['--chapters', '-y', '-o', concatPath, `...${clips.length} clips`] })
    await run(VIDEO_CONCAT, [
      '--chapters',
      '-y',
      '-o',
      concatPath,
      ...clips,
    ])
    log.info('video-concat finished', { concatPath })

    // The concatenator deliberately drops input metadata, so tag the result
    // here. `burned` keeps existing consumers working; `overlayed` is the
    // explicit marker that this file has already been processed.
    log.info('tagging concatenated output', { taggedPath })
    await run(FFMPEG, [
      '-hide_banner',
      '-loglevel',
      'error',
      '-y',
      '-i',
      concatPath,
      '-map',
      '0',
      '-map_metadata',
      '0',
      '-c',
      'copy',
      '-metadata',
      'burned=1',
      '-metadata',
      'overlayed=1',
      '-movflags',
      'use_metadata_tags',
      taggedPath,
    ])

    await rename(taggedPath, output)
    log.info(`wrote ${path.basename(output)}`, { output })
  } catch (error) {
    log.error(`concatenation failed for ${year}`, { error, output, concatPath, taggedPath })
    await rm(taggedPath, { force: true }).catch(() => {})
    throw error
  } finally {
    await rm(concatPath, { force: true }).catch(() => {})
  }
}

async function findOverlaidClips(dir: string): Promise<Map<string, string[]>> {
  const resolvedDir = path.resolve(dir)
  const entries = await readdir(resolvedDir, {
    withFileTypes: true,
    recursive: true,
  })

  const candidates: Array<{ year: string; file: string }> = []

  for (const entry of entries) {
    if (!entry.isFile() || !entry.name.toLowerCase().endsWith('.mp4')) continue

    // Ignore intermediate files from conversion, overlay and concatenation.
    if (
      entry.name.includes('.in_progress.') ||
      entry.name.includes('.overlaid.') ||
      entry.name.includes('.partial.') ||
      entry.name.includes('.concatenated.')
    ) continue

    const date = DATED_FILE.exec(entry.name)
    if (!date) continue

    const file = path.resolve(dir, path.join(entry.parentPath, entry.name))
    candidates.push({ year: date[2]!, file })
  }

  log.info('scanned for concatenation candidates', { dir: resolvedDir, totalEntries: entries.length, datedCandidates: candidates.length })

  const byYear = new Map<string, string[]>()
  const results = await mapWithConcurrency(candidates, PROBE_CONCURRENCY, async ({ year, file }) => ({
    year,
    file,
    overlaid: await hasBurnedOverlay(file),
  }))

  const skippedNotOverlaid: string[] = []
  for (const { year, file, overlaid } of results) {
    if (!overlaid) {
      skippedNotOverlaid.push(path.basename(file))
      continue
    }
    const clips = byYear.get(year) ?? []
    clips.push(file)
    byYear.set(year, clips)
  }

  if (skippedNotOverlaid.length > 0) {
    log.info('skipped dated mp4 files without burned/overlayed metadata', { count: skippedNotOverlaid.length, sample: skippedNotOverlaid.slice(0, 10) })
  }

  for (const clips of byYear.values()) {
    // Dated filenames sort chronologically, even when clips live in subfolders.
    clips.sort((a, b) => path.basename(a).localeCompare(path.basename(b)))
  }

  return byYear
}
