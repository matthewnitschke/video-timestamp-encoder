export type AppSettings = {
  parallelJobs: number
}

function parseParallelJobs(value: unknown, fallback: number): number {
  const parsed = typeof value === 'number' ? value : Number(value)
  if (Number.isInteger(parsed) && parsed >= 1) return parsed
  return fallback
}

const settings: AppSettings = {
  parallelJobs: parseParallelJobs(process.env.PARALLEL_JOBS, 1),
}

export function getSettings(): AppSettings {
  return { ...settings }
}

export function updateSettings(patch: Partial<Record<keyof AppSettings, unknown>>): AppSettings {
  if ('parallelJobs' in patch) settings.parallelJobs = parseParallelJobs(patch.parallelJobs, settings.parallelJobs)

  return getSettings()
}

// Every clip is normalized to one canvas, frame rate, and audio format while the
// date is burned in, so video-concat can join a whole year by stream copy
// instead of re-encoding it.
const NORMALIZATION_ARGS = [
  '--width', '1920',
  '--height', '1080',
  '--fps', '30000/1001',
  '--audio-rate', '48000',
]

export function overlayArgs(): string[] {
  return [...NORMALIZATION_ARGS]
}
