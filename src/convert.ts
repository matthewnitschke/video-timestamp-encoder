import { rm } from 'node:fs/promises'
import path from 'node:path'
import { Logger } from 'tslog';
import { pathExists, run } from './utils.ts';

const log = new Logger({ name: 'convert' });

const FFMPEG = process.env.FFMPEG ?? 'ffmpeg'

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
