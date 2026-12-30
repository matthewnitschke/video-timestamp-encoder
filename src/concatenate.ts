import { mkdtemp, readdir, rename, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { Logger } from 'tslog'
import { run } from './utils.ts'
import { hasBurnedMetadata } from './file-attributes.ts'

const log = new Logger({ name: 'concatenate' })

const FFMPEG = process.env.FFMPEG ?? 'ffmpeg'
const FFPROBE = process.env.FFPROBE ?? 'ffprobe'

const CANVAS_W = '3840'
const CANVAS_H = '2160'
const FPS = 30
const CRF = '18'
const PRESET = 'medium'
export const DEFAULT_OUTPUT = 'merged.mkv'

/** Escape the special characters in FFMETADATA chapter titles. */
function escapeChapterTitle(title: string): string {
  return title
    .replaceAll('\\', '\\\\')
    .replaceAll('=', '\\=')
    .replaceAll(';', '\\;')
    .replaceAll('#', '\\#')
    .replaceAll('\n', '\\n')
}

/** Direct child .mp4 files of `dir` with burned=1 metadata, sorted lexicographically like timestamp filenames. */
export async function findMp4Files(dir: string): Promise<string[]> {
  const entries = await readdir(path.resolve(dir), { withFileTypes: true })
  const mp4Files = entries
    .filter(
      (entry) =>
        entry.isFile() &&
        !entry.name.startsWith('.') &&
        entry.name.toLowerCase().endsWith('.mp4'),
    )
    .map((entry) => entry.name)
    .sort()
    .map((name) => path.join(path.resolve(dir), name))

  const burnedFiles: string[] = []
  for (const file of mp4Files) {
    if (await hasBurnedMetadata(file)) {
      burnedFiles.push(file)
    }
  }
  return burnedFiles
}

async function durationMs(file: string, signal?: AbortSignal): Promise<number> {
  const stdout = await run(
    FFPROBE,
    [
      '-v',
      'error',
      '-show_entries',
      'format=duration',
      '-of',
      'default=noprint_wrappers=1:nokey=1',
      file,
    ],
    signal,
  )

  const seconds = Number.parseFloat(stdout.trim())
  if (!Number.isFinite(seconds)) {
    throw new Error(`Could not read duration for ${path.basename(file)}`)
  }
  return Math.round(seconds * 1000)
}

/**
 * Normalize one clip to the concat canvas/codec settings. Each clip is encoded
 * independently so a large folder doesn't build one giant filter graph (which
 * can OOM ffmpeg when there are many 4K inputs).
 */
async function hasAudioStream(file: string, signal?: AbortSignal): Promise<boolean> {
  try {
    const out = await run(
      FFPROBE,
      ['-v', 'error', '-select_streams', 'a:0', '-show_entries', 'stream=index', '-of', 'csv=p=0', file],
      signal,
    )
    return out.trim().length > 0
  } catch {
    return false
  }
}

async function normalizeClip(
  input: string,
  output: string,
  signal?: AbortSignal,
): Promise<void> {
  const audio = await hasAudioStream(input, signal)
  const args = [
    '-hide_banner',
    '-loglevel',
    'error',
    '-y',
    '-i',
    input,
  ]
  if (!audio) {
    args.push('-f', 'lavfi', '-i', 'anullsrc=channel_layout=stereo:sample_rate=48000')
  }
  args.push(
    '-map', '0:v:0',
    '-map', audio ? '0:a:0' : '1:a:0',
    '-vf',
    `scale=${CANVAS_W}:${CANVAS_H}:force_original_aspect_ratio=decrease,pad=${CANVAS_W}:${CANVAS_H}:(ow-iw)/2:(oh-ih)/2:color=black,setsar=1,fps=${FPS},format=yuv420p`,
  )
  if (audio) {
    args.push('-af', 'aformat=sample_fmts=fltp:sample_rates=48000:channel_layouts=stereo')
  }
  args.push(
    '-c:v', 'libx264',
    '-crf', CRF,
    '-preset', PRESET,
    '-pix_fmt', 'yuv420p',
    '-g', String(FPS * 2),
    '-c:a', 'aac',
    '-b:a', '192k',
  )
  if (!audio) args.push('-shortest')
  args.push('-movflags', '+faststart', output)
  await run(FFMPEG, args, signal)
}

/**
 * Merge every .mp4 clip directly inside `dir` into `<dir>/<outputName>`,
 * normalizing video/audio streams one clip at a time and writing one chapter
 * per source clip. Normalized segments are then stream-copied into the final
 * container via the concat demuxer.
 */
export async function concatenateFolder(
  dir: string,
  signal?: AbortSignal,
  outputName = DEFAULT_OUTPUT,
): Promise<string> {
  const resolvedDir = path.resolve(dir)
  const files = await findMp4Files(resolvedDir)
  if (files.length === 0) {
    throw new Error(`No .mp4 files with burned metadata found in ${resolvedDir}`)
  }

  log.info('Concatenating clips', { dir: resolvedDir, count: files.length })

  // Keep temp files on the same filesystem as the output (media storage), not
  // /tmp which may be small in containers. Hidden prefix keeps them out of scans.
  const tempDir = await mkdtemp(path.join(resolvedDir, '.video-concat-'))
  try {
    const ffmeta = path.join(tempDir, 'chapters.txt')
    const concatList = path.join(tempDir, 'concat.txt')
    let meta = ';FFMETADATA1\n'
    const normalized: string[] = []
    let offsetMs = 0

    for (const [idx, file] of files.entries()) {
      const part = path.join(tempDir, `part-${String(idx).padStart(5, '0')}.mp4`)
      log.info(`Normalizing clip ${idx + 1}/${files.length}`, { file: path.basename(file) })
      await normalizeClip(file, part, signal)
      normalized.push(part)

      const endMs = offsetMs + (await durationMs(part, signal))
      const title = escapeChapterTitle(path.parse(file).name)
      meta += `\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=${offsetMs}\nEND=${endMs}\ntitle=${title}\n`
      offsetMs = endMs
    }

    await writeFile(ffmeta, meta)
    await writeFile(
      concatList,
      normalized.map((file) => `file '${file.replaceAll("'", "'\\''")}'\n`).join(''),
    )

    const outputPath = path.join(resolvedDir, outputName)
    const args = [
      '-hide_banner',
      '-loglevel',
      'error',
      '-y',
      '-f',
      'concat',
      '-safe',
      '0',
      '-i',
      concatList,
      '-i',
      ffmeta,
      '-map',
      '0:v:0',
      '-map',
      '0:a:0?',
      '-map_metadata',
      '1',
      '-map_chapters',
      '1',
      '-c',
      'copy',
    ]

    if (outputPath.toLowerCase().endsWith('.mp4')) {
      args.push('-movflags', '+faststart')
    }

    // Write to a hidden temp file (with the same extension) first so a failed
    // or cancelled merge never leaves a partial output behind.
    const tempOutput = path.join(
      resolvedDir,
      `.${outputName}.${process.pid}.in_progress${path.extname(outputName)}`,
    )
    args.push(tempOutput)

    log.info(`Merging ${files.length} normalized clips into ${outputPath}...`)
    try {
      await run(FFMPEG, args, signal)
      await rename(tempOutput, outputPath)
    } catch (error) {
      await rm(tempOutput, { force: true }).catch(() => {})
      throw error
    }
    log.info(`Done. Chapters written to ${outputPath}.`)

    return outputPath
  } finally {
    await rm(tempDir, { recursive: true, force: true }).catch(() => {})
  }
}
