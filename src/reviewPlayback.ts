// 只对正常播放且播放器有声的连续片段计时。拖动、暂停、静音及倍速均断开区间。
export type HeardSpan = [number,number];
type Sample = {media: number; wall: number};
export class ReviewPlayback {
  private last?: Sample;
  private ranges: HeardSpan[] = [];
  stop() { this.last = undefined; }
  sample(media: number, wall: number, audible: boolean) {
    const previous = this.last;
    this.last = audible && Number.isFinite(media) && media >= 0 && Number.isFinite(wall) ? {media,wall} : undefined;
    if (!previous || !this.last || media <= previous.media || wall < previous.wall ||
        media - previous.media > wall - previous.wall + 100) return;
    const tail = this.ranges[this.ranges.length - 1];
    if (tail?.[1] === previous.media) tail[1] = media;
    else this.ranges.push([previous.media,media]);
  }
  // 再与 WebView 自身的已播放区间取交集，不把播放头所在位置视为覆盖。
  spans(played: TimeRanges, duration: number): HeardSpan[] {
    if (!Number.isFinite(duration) || duration <= 0) return [];
    const rows: HeardSpan[] = [];
    for (let i = 0; i < played.length; i++) {
      const start = Math.ceil(1000*played.start(i));
      const end = Math.min(duration,Math.floor(1000*played.end(i)));
      if (!(end > start)) continue;
      for (const [a,b] of this.ranges) {
        if (a < end && start < b) rows.push([Math.max(a,start),Math.min(b,end)]);
      }
    }
    const out: HeardSpan[] = [];
    for (const [a,b] of rows.sort((l,r)=>l[0]-r[0])) {
      const last = out[out.length-1];
      if (last && a <= last[1]) last[1] = Math.max(b,last[1]);
      else if (b > a) out.push([a,b]);
    }
    return out;
  }
}
