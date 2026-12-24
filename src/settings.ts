export type AppSettings = {
  parallelJobs: number
}

function parseParallelJobs(value: unknown, fallback: number): number {
  const parsed = typeof value === 'number' ? value : Number(value)
  if (Number.isInteger(parsed) && parsed >= 1) return parsed
  return fallback
}

const settings: AppSettings = {
  parallelJobs: parseParallelJobs(process.env.PARALLEL_JOBS, 2),
}

export function getSettings(): AppSettings {
  return { ...settings }
}

export function updateSettings(patch: Partial<Record<keyof AppSettings, unknown>>): AppSettings {
  if ('parallelJobs' in patch) settings.parallelJobs = parseParallelJobs(patch.parallelJobs, settings.parallelJobs)

  return getSettings()
}

