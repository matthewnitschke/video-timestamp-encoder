import { serve } from '@hono/node-server'
import { Hono } from 'hono'
import path from 'node:path';
import { FileWatcher } from './watcher.ts';
import { burnOverlay, convertToMp4 } from './convert.ts';
import { Logger } from 'tslog';

const log = new Logger();

const DIR = process.env.MEDIA_DIR
if (!DIR) throw Error('Missing MEDIA_DIR env var')

const watcher = new FileWatcher(
  path.resolve(DIR), 
  async (file) => {
    await convertToMp4(file);
    await burnOverlay(file);
  },
  (e) => log.error('ERROR', e)
);

const app = new Hono()

function formatTime(duration: Temporal.Duration | undefined) {
  if (!duration) return '';

  let hour = Math.abs(duration.hours);
  let min = Math.abs(duration.minutes);
  let sec = Math.abs(duration.seconds);

  return `(${hour}hr ${min}min ${sec}sec)`
}

app.get('/', (c) => {
  let timeSince = watcher.processing?.startTime
    ?.toTemporalInstant()
    .since(Temporal.Now.instant())

  return c.text(
    [
      `Queue size: ${watcher.queue.size}`,
      watcher.processing 
        ? `Processing: ${formatTime(timeSince)} `
        : `Processing: none`
    ].join('\n')
  )
})

app.get('/sync', (c) => {
  watcher.reProcess();

  return c.redirect('/')
})

serve({
  fetch: app.fetch,
  port: 3000
}, (info) => {
  console.log(`Server is running on http://localhost:${info.port}`)
})
