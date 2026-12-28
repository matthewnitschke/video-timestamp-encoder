import { rename, rm } from 'node:fs/promises'
import path from 'node:path'
import { Logger } from 'tslog';
import { pathExists, run } from './utils.ts';

const log = new Logger({ name: 'convert' });

const FFMPEG = process.env.FFMPEG ?? 'ffmpeg'

export async function convertToMp4(filePath: string, signal?: AbortSignal): Promise<string> {
  log.info('Converting to mp4', { filePath })
  if (filePath.toLowerCase().endsWith('.mp4')) return filePath;

  const outputPath = filePath.replace(/\.[^.]+$/, '.mp4')
  const outputName = path.basename(outputPath)

  if (await pathExists(outputPath)) {
    console.log(`${filePath}: ${outputName} already exists, skipping`)
    return filePath;
  }

  const tempPath = path.join(
    path.dirname(filePath),
    `.${path.basename(filePath)}.${process.pid}.in_progress.mp4`,
  )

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
      'libx264',
      '-pix_fmt',
      'yuv420p',
      '-r',
      '30',
      '-c:a',
      'aac',
      '-ar',
      '48000',
      '-ac',
      '2',
      '-b:a',
      '192k',
      tempPath,
    ], signal)

    await rename(tempPath, outputPath)
    await rm(filePath)

    return outputPath;
  } catch (error) {
    await rm(tempPath, { force: true }).catch(() => {})
    throw error;
  }
}
