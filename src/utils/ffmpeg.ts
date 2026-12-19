import { spawn } from 'node:child_process';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';

export interface FfmpegInfo {
  path: string;
  /**
   * ffmpeg's own VP9 decoder drops the alpha plane; only the libvpx one keeps the transparent
   * background of a video sticker.
   */
  hasLibvpxVp9: boolean;
}

export interface GifProfile {
  /** Wider input is scaled down to this width; narrower input is left as it is */
  maxWidth: number;
  /** 10, 12.5, 20 or 25 give even frame timing: GIF frame delays are whole hundredths of a second */
  fps: number;
  /** Keep the input's alpha channel as GIF transparency */
  transparent: boolean;
  /**
   * Dithering hides the banding of a 256-colour palette in photographic clips, at the cost of
   * larger files and of noise in flat-coloured drawings. Default true.
   */
  dither?: boolean;
}

const run = (
  command: string,
  args: string[],
  timeoutMs: number,
): Promise<{ code: number | null; stdout: Buffer; stderr: string }> =>
  new Promise((resolve, reject) => {
    const child = spawn(command, args, { stdio: ['ignore', 'pipe', 'pipe'] });
    const stdout: Buffer[] = [];
    const stderr: Buffer[] = [];
    const timer = setTimeout(() => child.kill('SIGKILL'), timeoutMs);
    child.stdout.on('data', (chunk: Buffer) => stdout.push(chunk));
    child.stderr.on('data', (chunk: Buffer) => stderr.push(chunk));
    child.on('error', (e) => {
      clearTimeout(timer);
      reject(e);
    });
    child.on('close', (code) => {
      clearTimeout(timer);
      resolve({ code, stdout: Buffer.concat(stdout), stderr: Buffer.concat(stderr).toString('utf8') });
    });
  });

/** Find out whether ffmpeg can be run and what it can decode; undefined when it cannot be run */
export const probeFfmpeg = async (ffmpegPath = 'ffmpeg'): Promise<FfmpegInfo | undefined> => {
  try {
    const { code, stdout } = await run(ffmpegPath, ['-hide_banner', '-decoders'], 10_000);
    if (code !== 0) return undefined;
    return { path: ffmpegPath, hasLibvpxVp9: /\blibvpx-vp9\b/.test(stdout.toString('utf8')) };
  } catch {
    return undefined;
  }
};

const convertToGif = async (
  ffmpeg: FfmpegInfo,
  input: Buffer,
  profile: GifProfile,
  timeoutMs: number,
): Promise<Buffer> => {
  // Without the libvpx decoder there is no alpha to keep, and the result has an opaque background
  const transparent = profile.transparent && ffmpeg.hasLibvpxVp9;
  const filter = [
    `fps=${profile.fps}`,
    `scale=w='min(${profile.maxWidth},iw)':h=-1:flags=lanczos`,
    `split[a][b];[a]palettegen${transparent ? '=reserve_transparent=1' : ''}[p]`,
  ].join(',') + `;[b][p]paletteuse=${[
    ...(transparent ? ['alpha_threshold=128'] : []),
    `dither=${profile.dither === false ? 'none' : 'sierra2_4a'}`,
  ].join(':')}`;

  // Temp files rather than pipes: an MP4 whose index sits at its end cannot be read from a pipe
  const dir = await fs.mkdtemp(path.join(os.tmpdir(), 'tietie-ffmpeg-'));
  try {
    const inputPath = path.join(dir, 'input');
    const outputPath = path.join(dir, 'output.gif');
    await fs.writeFile(inputPath, input);

    const attempt = async (forceLibvpx: boolean) =>
      run(
        ffmpeg.path,
        [
          '-hide_banner', '-loglevel', 'error', '-nostdin', '-y',
          ...(forceLibvpx ? ['-c:v', 'libvpx-vp9'] : []),
          '-i', inputPath,
          '-an', '-vf', filter, '-loop', '0', '-f', 'gif', outputPath,
        ],
        timeoutMs,
      );

    let result = await attempt(transparent);
    if (result.code !== 0 && transparent) {
      // The input was not VP9 after all: let ffmpeg pick the decoder
      result = await attempt(false);
    }
    if (result.code !== 0) {
      const reason = result.code === null ? 'timed out' : result.stderr.trim().split('\n').pop() || `exit code ${result.code}`;
      throw new Error(`ffmpeg could not convert the file: ${reason}`);
    }
    return await fs.readFile(outputPath);
  } finally {
    await fs.rm(dir, { recursive: true, force: true }).catch(() => {});
  }
};

// One conversion at a time: a burst of stickers must not start a pile of ffmpeg processes
let queue: Promise<unknown> = Promise.resolve();

/** Convert a short clip (MP4, WebM, ...) to an animated GIF that loops forever */
export const transcodeToGif = (
  ffmpeg: FfmpegInfo,
  input: Buffer,
  profile: GifProfile,
  timeoutMs = 60_000,
): Promise<Buffer> => {
  const task = queue.then(() => convertToGif(ffmpeg, input, profile, timeoutMs));
  queue = task.catch(() => {});
  return task;
};
