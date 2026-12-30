import { rename, rm, unlink } from 'node:fs/promises'
import path from 'node:path'
import { Logger } from 'tslog'
import { run } from './utils.ts'
import { invalidateTags } from './file-attributes.ts'
import { updateTrimFile } from './trim-state.ts'

const FFMPEG = process.env.FFMPEG ?? 'ffmpeg'
const log = new Logger({ name: 'trim-apply' })

export type TrimApplyJob = {
  targetDir: string
  month: string
  file: string
  filePath: string
  start: number
  end: number
}

/**
 * Re-encode the segment `[start, end]` of `filePath` in place, preserving
 * metadata tags (including burned=1) so concatenation still picks the file up.
 */
export async function trimVideoSegment(
  filePath: string,
  start: number,
  end: number,
  signal?: AbortSignal,
): Promise<void> {
  const ext = path.extname(filePath)
  const tempPath = path.join(
    path.dirname(filePath),
    `.${path.basename(filePath, ext)}.${process.pid}.in_progress${ext}`,
  )

  const duration = end - start
  if (duration <= 0) throw new Error(`Invalid trim range: ${start}–${end}`)

  log.info('Trimming video', { filePath, start, end, duration })

  try {
    await run(FFMPEG, [
      '-hide_banner',
      '-loglevel', 'error',
      '-y',
      '-ss', String(start),
      '-i', filePath,
      '-t', String(duration),
      '-map_metadata', '0',
      '-movflags', 'use_metadata_tags',
      '-c:v', 'libx264',
      '-pix_fmt', 'yuv420p',
      '-r', '30',
      '-c:a', 'aac',
      '-ar', '48000',
      '-ac', '2',
      '-b:a', '192k',
      tempPath,
    ], signal)

    await rename(tempPath, filePath)
    invalidateTags(filePath)
  } catch (error) {
    await rm(tempPath, { force: true }).catch(() => {})
    throw error
  }
}

export async function deleteVideoFile(filePath: string): Promise<void> {
  log.info('Deleting video', { filePath })
  await unlink(filePath)
  invalidateTags(filePath)
}

export async function processTrimJob(job: TrimApplyJob, signal: AbortSignal): Promise<void> {
  await trimVideoSegment(job.filePath, job.start, job.end, signal)
  log.info('Trim complete, clearing trim points', { file: job.file, month: job.month })
  await updateTrimFile(job.targetDir, job.file, { trimPoints: [] })
}
