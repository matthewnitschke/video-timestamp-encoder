import fs from 'node:fs';
import { access, constants, readdir } from 'node:fs/promises';
import path from 'node:path';
import { Logger } from 'tslog';
import { hasBurnedOverlay } from './burn-overlay.ts';
import { pathExists } from './utils.ts';

const log = new Logger({ name: 'watcher' })

export class FileWatcher {
  queue = new Set<string>();
  processing: {
    fileName: string,
    startTime: Date
  } | undefined;

  errors: Error[] = []

  private onProcess: (path: string) => Promise<void>;
  private dir: string;

  constructor(
    dir: string, 
    onProcess: (path: string) => Promise<void>,
  ) {
    this.dir = dir;
    this.onProcess = onProcess;

    this.cycle();

    fs.watch(
      dir, 
      { recursive: true }, 
      (eventType, filename) => {
        if (!filename || eventType !== 'change') return;
        this.addToQueue(filename)
      }
    ).on('error', (error) => this.handleError(error));

    this.initializeQueue();
  }

  async addToQueue(filename: string) {

    // dont add in-progress conversions to the queue
    if (
      filename.includes('.in_progress.') || 
      filename.includes('.overlaid.') || 
      filename.includes('.partial.')
    ) return;
    
    const absPath = path.resolve(this.dir, filename);
    
    // if the file is moved outside of the path, it reports the _old_
    // location. Only process for files in the dir
    if (!await pathExists(absPath)) return;
    
    // if the overlay has already been burned, skip adding to the queue
    if (await hasBurnedOverlay(absPath)) return;

    this.queue.add(absPath);
  }

  private async initializeQueue() {
    const entries = await readdir(this.dir, { withFileTypes: true, recursive: true });

    entries
      .filter((ent) => ent.isFile())
      .map((ent) => path.join(ent.parentPath, ent.name))
      .forEach((filePath) => this.addToQueue(filePath))
  }

  private async cycle() {
    const _recycle = () => setTimeout(() => { void this.cycle(); }, 250);

    const filePath = this.queue.values().next().value
    if (!filePath) {
      _recycle()
      return;
    };

    this.queue.delete(filePath);
    this.processing = {
      fileName: path.basename(filePath),
      startTime: new Date()
    }

    try {
      await this.onProcess(filePath)
    } catch(e) {
      this.handleError(e);
    } finally {
      this.processing = undefined;
      
      // start another cycle
      _recycle()
    }
  }

  private handleError(error: unknown) {
    if (Error.isError(error)) {
      this.errors.push(error)
    } else if (typeof error === 'string') {
      this.errors.push(new Error(error))
    } else {
      this.errors.push(new Error(`Unknown Error: ${error}`))
    }

    log.error(this.errors[this.errors.length - 1])
  }
}
