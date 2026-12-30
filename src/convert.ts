import { existsSync } from 'node:fs'
import { rm } from 'node:fs/promises'
import path from 'node:path'
import { Logger } from 'tslog'
import { burnOverlay, hasBurnedOverlay } from './burn-overlay.ts'
import { invalidateTags } from './file-attributes.ts'
import { updateTrimFile, type TrimFileState } from './trim-state.ts'

const log = new Logger({ name: 'convert' })

export type ConvertJob = {
  kind: 'convert' | 'delete'
  /** Absolute path to the source file on disk. */
  filePath: string
  /** Folder whose .trim-state.json tracks this file. */
  targetDir: string
  /** Key of this file inside targetDir's .trim-state.json (relative path). */
  trimKey: string
  /** Trim window in seconds; convert jobs only. */
  trim?: { start: number; end: number }
  /** Whether the date still needs to be drawn (false for already-burned clips). */
  overlay?: boolean
}

export function outputPathFor(filePath: string): string {
  return filePath.toLowerCase().endsWith('.mp4')
    ? filePath
    : filePath.replace(/\.[^.]+$/, '.mp4')
}

/**
 * Decide what Convert should do with a video file given its trim-state entry:
 * delete it, trim (and stamp/convert) it, convert an unburned .mov to .mp4 +
 * overlay, or leave it alone if there is nothing to do.
 */
export function planFileAction(
  entry: TrimFileState | undefined,
  alreadyBurned: boolean,
  ext: string,
):
  | { kind: 'delete' }
  | { kind: 'convert'; trim?: { start: number; end: number }; overlay: boolean }
  | null {
  if (entry?.deleted) return { kind: 'delete' }

  const points = entry?.trimPoints
  if (points && points.length === 2 && points[0] >= 0 && points[0] < points[1]) {
    return {
      kind: 'convert',
      trim: { start: points[0], end: points[1] },
      overlay: !alreadyBurned,
    }
  }

  if (ext === '.mov' && !alreadyBurned) {
    return { kind: 'convert', overlay: true }
  }

  return null
}

export function describeConvertJob(job: ConvertJob): string {
  if (job.kind === 'delete') return 'delete'
  if (job.trim) return job.overlay === false ? 'trim' : 'trim + stamp'
  return 'convert + stamp'
}

/**
 * Apply a single Convert queue item: either delete a marked file, or run
 * trimming + conversion to .mp4 + date overlay in one encode pass and remove
 * the original source when its path differs from the output. Trim-state marks
 * are only cleared after the work succeeds.
 */
export async function runConvertJob(job: ConvertJob, signal: AbortSignal): Promise<void> {
  if (job.kind === 'delete') {
    log.info('Deleting marked video', { filePath: job.filePath })
    await rm(job.filePath, { force: true })
    invalidateTags(job.filePath)
    await updateTrimFile(job.targetDir, job.trimKey, { deleted: false, trimPoints: [] })
    return
  }

  const outputPath = outputPathFor(job.filePath)
  const inPlace = path.resolve(outputPath) === path.resolve(job.filePath)
  const drawOverlay = (job.overlay ?? true) && !(await hasBurnedOverlay(job.filePath))

  if (!drawOverlay && !job.trim && inPlace) {
    await updateTrimFile(job.targetDir, job.trimKey, { trimPoints: [] })
    return
  }

  if (!inPlace && existsSync(outputPath)) {
    const error = new Error(
      `output ${outputPath} already exists; skipping ${path.basename(job.filePath)}`,
    )
    log.warn(error.message)
    throw error
  }

  try {
    await burnOverlay(job.filePath, signal, {
      outputPath,
      start: job.trim?.start,
      end: job.trim?.end,
      overlay: drawOverlay,
    })
  } catch (error) {
    log.error('convert job failed', {
      filePath: job.filePath,
      outputPath,
      message: error instanceof Error ? error.message : String(error),
    })
    throw error
  }

  if (!inPlace) {
    await rm(job.filePath)
    invalidateTags(job.filePath)
  }

  await updateTrimFile(job.targetDir, job.trimKey, { trimPoints: [] })
  log.info('Convert job complete', {
    filePath: job.filePath,
    outputPath,
    action: describeConvertJob(job),
  })
}
