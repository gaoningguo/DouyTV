// Native PiP belongs to a video element, not to the React route or Feed index.
const players = new WeakSet<Element>();
let pending: Promise<unknown> | undefined;

export function trackPlayer(video: HTMLVideoElement) {
  players.add(video);
}

// Called only for the active player, never for adjacent preloaded slides.
export function followPictureInPicture(video: HTMLVideoElement) {
  let disposed = false;
  const transfer = async () => {
    // A fast swipe can activate another slide while the previous request is resolving.
    while (pending) await pending;
    const owner = document.pictureInPictureElement;
    if (disposed || !owner || owner === video || !players.has(owner) ||
        !video.isConnected || !video.videoWidth || video.readyState < 1 ||
        video.disablePictureInPicture || !video.requestPictureInPicture) return;
    // Do not exit first: opening a new PiP session would require another user gesture.
    const request = video.requestPictureInPicture().catch((err) => {
      if (!disposed) console.warn("[PiP] 切换失败", err);
    });
    pending = request;
    await request;
    if (pending === request) pending = undefined;
  };
  video.addEventListener("loadedmetadata", transfer);
  video.addEventListener("playing", transfer);
  void transfer();
  return () => {
    disposed = true;
    video.removeEventListener("loadedmetadata", transfer);
    video.removeEventListener("playing", transfer);
  };
}

// ArtPlayer.destroy clears src. Keep a paused PiP owner alive across a loading
// screen, but release it on handoff, manual close, or a failed navigation.
export function retirePlayer(video: HTMLVideoElement, destroy: () => void) {
  if (document.pictureInPictureElement !== video) {
    players.delete(video);
    destroy();
    return;
  }
  video.pause();
  const release = () => {
    clearTimeout(timer);
    video.removeEventListener("leavepictureinpicture", release);
    players.delete(video);
    destroy();
  };
  const timer = setTimeout(release, 15000);
  video.addEventListener("leavepictureinpicture", release);
}
