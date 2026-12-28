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
 * Merge every .mp4 clip directly inside `dir` into `<dir>/<outputName>`,
 * normalizing video/audio streams and writing one chapter per source clip.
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

  const tempDir = await mkdtemp(path.join(tmpdir(), 'video-concat-'))
  try {
    const ffmeta = path.join(tempDir, 'chapters.txt')
    let meta = ';FFMETADATA1\n'
    const inputs: string[] = []
    const filterParts: string[] = []
    const concatInputs: string[] = []
    let offsetMs = 0

    for (const [idx, file] of files.entries()) {
      const endMs = offsetMs + (await durationMs(file, signal))
      const title = escapeChapterTitle(path.parse(file).name)

      meta += `\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=${offsetMs}\nEND=${endMs}\ntitle=${title}\n`
      inputs.push('-i', file)
      filterParts.push(
        `[${idx}:v]scale=${CANVAS_W}:${CANVAS_H}:force_original_aspect_ratio=decrease,pad=${CANVAS_W}:${CANVAS_H}:(ow-iw)/2:(oh-ih)/2:color=black,setsar=1,fps=${FPS},format=yuv420p[v${idx}]`,
        `[${idx}:a]aformat=sample_fmts=fltp:sample_rates=48000:channel_layouts=stereo[a${idx}]`,
      )
      concatInputs.push(`[v${idx}][a${idx}]`)
      offsetMs = endMs
    }

    await writeFile(ffmeta, meta)

    const filterComplex = [
      ...filterParts,
      `${concatInputs.join('')}concat=n=${files.length}:v=1:a=1[vout][aout]`,
    ].join(';')

    const outputPath = path.join(resolvedDir, outputName)
    const args = [
      '-hide_banner',
      '-loglevel',
      'error',
      '-y',
      ...inputs,
      '-i',
      ffmeta,
      '-filter_complex',
      filterComplex,
      '-map',
      '[vout]',
      '-map',
      '[aout]',
      '-map_metadata',
      String(files.length),
      '-c:v',
      'libx264',
      '-crf',
      CRF,
      '-preset',
      PRESET,
      '-pix_fmt',
      'yuv420p',
      '-g',
      String(FPS * 2),
      '-c:a',
      'aac',
      '-b:a',
      '192k',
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

    log.info(`Merging ${files.length} clips into ${outputPath} (${CANVAS_W}x${CANVAS_H} @ ${FPS}fps)...`)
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
