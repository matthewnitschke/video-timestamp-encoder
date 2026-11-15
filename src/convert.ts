import { execFile } from 'node:child_process'
import { existsSync } from 'node:fs'
import { mkdtemp, readdir, rename, rm, stat, writeFile } from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { pathToFileURL } from 'node:url'
import { promisify } from 'node:util'
import { Logger } from 'tslog';

const log = new Logger({ name: 'convert' });

const execFileAsync = promisify(execFile)

export const VIDEO_EXTENSIONS = new Set([
  'mp4',
  'mov',
  'avi',
  'mkv',
  'm4v',
  'mpg',
  'mpeg',
  'wmv',
  'webm',
  '3gp',
  'ts',
])

const FFMPEG = process.env.FFMPEG ?? 'ffmpeg'
const FFPROBE = process.env.FFPROBE ?? 'ffprobe'
export const FONT = path.join(import.meta.dirname, 'B612Mono-Regular.ttf')

const OVERLAY_DIR = path.join(import.meta.dirname, 'rust-overlay')
const RUST_OVERLAY =
  process.env.RUST_OVERLAY ?? path.join(OVERLAY_DIR, 'target', 'release', 'video-date-overlay')

export async function convertToMp4(filePath: string) {
  log.info('Converting to mp4', { filePath })
  if (filePath.toLowerCase().endsWith('.mp4')) return;

  const outputPath = filePath.replace(/\.[^.]+$/, '.mp4')
  const outputName = path.basename(outputPath)

  if (await pathExists(outputPath)) {
    console.log(`${filePath}: ${outputName} already exists, skipping`)
    return;
  }

  try {
    await run(FFMPEG, [
      '-hide_banner',
      '-loglevel',
      'error',
      '-y',
      '-i',
      filePath,
      '-map_metadata',
      '0',
      '-movflags',
      'use_metadata_tags',
      '-c:v',
      'copy',
      '-c:a',
      'copy',
      outputPath,
    ])

    await rm(filePath)
  } catch (error) {
    await rm(outputPath, { force: true }).catch(() => {})
    throw error;
  }
}

export async function burnOverlay(
  filePath: string,
): Promise<void> {
  if (!filePath.toLowerCase().endsWith('.mp4')) return;

  const dir = path.dirname(filePath);
  const file = path.basename(filePath);

  if ((await getFormatTag(filePath, 'burned')) === '1') {
    log.info(`${filePath}: already burned, skipping`)
    return
  }

  const label = await getCreationTime(filePath)
  log.info('label analysis', filePath, label)
  const workingPath = path.join(dir, `.${file}.in_progress.mp4`)
  const tmpDir = await mkdtemp(path.join(os.tmpdir(), 'filename-overlay-'))
  const textFile = path.join(tmpDir, 'label.txt')

  console.log(`Burning Overlay: ${file} -> ${label}`)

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
    ])

    await rm(filePath)
    await rename(workingPath, filePath)
  } catch (error) {
    await rm(workingPath, { force: true }).catch(() => {})
    throw error;
  } finally {
    await rm(tmpDir, { recursive: true, force: true }).catch(() => {})
  }
  
}

export async function burnOverlayRust(filePath: string): Promise<void> {
  if (!filePath.toLowerCase().endsWith('.mp4')) return;

  const file = path.basename(filePath);

  if ((await getFormatTag(filePath, 'burned')) === '1') {
    log.info(`${filePath}: already burned, skipping`)
    return
  }

  if (!existsSync(RUST_OVERLAY)) {
    throw new Error(
      `missing ${RUST_OVERLAY}; build it with "cargo build --release" in ${OVERLAY_DIR}`,
    )
  }

  log.info('Burning overlay (rust)', filePath)

  await run(RUST_OVERLAY, ['--in-place', '--quiet', filePath])

  log.info(`Burned overlay: ${file}`)
}

export function isVideoFile(filename: string): boolean {
  return VIDEO_EXTENSIONS.has(path.extname(filename).slice(1).toLowerCase())
}

async function pathExists(target: string): Promise<boolean> {
  try {
    await stat(target)
    return true
  } catch {
    return false
  }
}

async function run(command: string, args: string[]): Promise<string> {
  const { stdout } = await execFileAsync(command, args, { maxBuffer: 32 * 1024 * 1024 })
  return stdout
}

async function getCreationTime(filePath: string): Promise<string> {
  // 2025-01-21_19-50-09
  let date = path.basename(filePath).split('_')[0];
  let [year, month, day] = date.split('-');
  return `${parseInt(month)}/${parseInt(day)}/${parseInt(year)}`
}

async function getFormatTag(filePath: string, tag: string): Promise<string | null> {
  try {
    const stdout = await run(FFPROBE, [
      '-v',
      'quiet',
      '-print_format',
      'json',
      '-show_format',
      filePath,
    ])
    return JSON.parse(stdout)?.format?.tags?.[tag] ?? null
  } catch {
    return null
  }
}


function escapeFilterValue(value: string): string {
  return value.replace(/\\/g, '\\\\').replace(/:/g, '\\:').replace(/'/g, "\\'")
}
