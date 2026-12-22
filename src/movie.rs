//! A movie written from two ScreenCaptureKit streams, for a window recording with system
//! audio. A stream's one filter decides both what it sees and what it hears: a window's
//! filter hears only that window's app, so the picture comes from a stream of the window and
//! the sound from a stream of the display. SCRecordingOutput writes a single stream, so the
//! samples come through here into an AVAssetWriter instead. Both streams stamp their samples
//! with the host clock, which keeps sound and picture in sync without aligning anything.

use crate::pipeline::{
    AAC, CFRelease, CMSampleBufferGetImageBuffer, CMSampleBufferGetPresentationTimeStamp, PixelBuffer, Sample, WRITER_COMPLETED, dict, key,
    ns, num, seconds,
};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, Bool, ProtocolObject};
use objc2::{AllocAnyThread, DefinedClass, class, define_class, msg_send};
use objc2_av_foundation::{
    AVVideoAverageBitRateKey, AVVideoCodecKey, AVVideoCodecTypeHEVC, AVVideoColorPrimariesKey, AVVideoColorPrimaries_ITU_R_709_2,
    AVVideoColorPropertiesKey, AVVideoCompressionPropertiesKey, AVVideoExpectedSourceFrameRateKey, AVVideoHeightKey,
    AVVideoTransferFunctionKey, AVVideoTransferFunction_ITU_R_709_2, AVVideoWidthKey, AVVideoYCbCrMatrixKey,
    AVVideoYCbCrMatrix_ITU_R_709_2,
};
use objc2_core_media::{CMClock, CMSampleBuffer, CMTime};
use objc2_foundation::{NSError, NSObject, NSObjectProtocol, NSURL};
use objc2_screen_capture_kit::{SCStream, SCStreamOutput, SCStreamOutputType};
use std::ffi::c_void;
use std::path::Path;
use std::sync::{Mutex, mpsc};
use std::time::Duration;

/// Bits a pixel a frame: generous, so text stays crisp through the export's second encode.
const BITS: f64 = 0.08;

unsafe extern "C" {
    fn CFRetain(cf: *const c_void) -> *const c_void;
}

fn host_now() -> CMTime { unsafe { CMClock::host_time_clock().time() } }

/// The last frame appended, kept to show again at the end.
struct Frame(*mut PixelBuffer);

impl Frame {
    /// # Safety: `buffer` is a live CVPixelBuffer.
    unsafe fn keep(buffer: *mut PixelBuffer) -> Self {
        unsafe { CFRetain(buffer.cast()) };
        Frame(buffer)
    }
}

impl Drop for Frame {
    fn drop(&mut self) { unsafe { CFRelease(self.0.cast()) } }
}

struct Writer {
    writer: Retained<AnyObject>,
    video: Retained<AnyObject>,
    frames: Retained<AnyObject>,
    system: Retained<AnyObject>,
    microphone: Option<Retained<AnyObject>>,
    /// The first frame's time, which starts the movie, and the last one's.
    first: Option<CMTime>,
    last: Option<(CMTime, Frame)>,
    done: bool,
}

// SAFETY: only touched behind Sink's mutex.
unsafe impl Send for Writer {}

fn ready(input: &AnyObject) -> bool {
    let ready: Bool = unsafe { msg_send![input, isReadyForMoreMediaData] };
    ready.as_bool()
}

impl Writer {
    fn append(&mut self, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
        if self.done { return }
        let raw = std::ptr::from_ref(sample).cast::<Sample>();
        let at = unsafe { CMSampleBufferGetPresentationTimeStamp(raw) };
        if kind == SCStreamOutputType::Screen {
            // A stream says "nothing changed" with a sample that has no picture.
            let buffer = unsafe { CMSampleBufferGetImageBuffer(raw) };
            if buffer.is_null() { return }
            if self.first.is_none() {
                let _: () = unsafe { msg_send![&self.writer, startSessionAtSourceTime: at] };
                self.first = Some(at);
            }
            self.show(buffer, at);
            return;
        }
        // Sound from before the first frame has no place in the movie.
        if self.first.is_none_or(|first| seconds(at) < seconds(first)) { return }
        let input = if kind == SCStreamOutputType::Audio { Some(&self.system) } else { self.microphone.as_ref() };
        if let Some(input) = input && ready(input) {
            let _: Bool = unsafe { msg_send![&**input, appendSampleBuffer: sample] };
        }
    }

    /// Appends a frame, unless the encoder is behind (a dropped frame, not a stall).
    fn show(&mut self, buffer: *mut PixelBuffer, at: CMTime) {
        if self.last.as_ref().is_some_and(|(last, _)| seconds(at) <= seconds(*last)) || !ready(&self.video) { return }
        let ok: Bool = unsafe { msg_send![&self.frames, appendPixelBuffer: buffer, withPresentationTime: at] };
        if ok.as_bool() { self.last = Some((at, unsafe { Frame::keep(buffer) })) }
    }
}

struct Ivars { writer: Mutex<Writer> }

define_class!(
    // SAFETY: NSObject has no subclassing requirements and Sink has no Drop.
    #[unsafe(super(NSObject))]
    #[name = "ClipMovieSink"]
    #[ivars = Ivars]
    struct Sink;

    unsafe impl NSObjectProtocol for Sink {}

    unsafe impl SCStreamOutput for Sink {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn output(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            autoreleasepool(|_| self.ivars().writer.lock().unwrap().append(sample, kind));
        }
    }
);

/// The movie being written.
pub struct Movie {
    sink: Retained<Sink>,
    queue: DispatchRetained<DispatchQueue>,
}

impl Movie {
    /// Opens a QuickTime movie of `size` pixels at `path`, with a system audio track and,
    /// when asked, a microphone one.
    pub fn create(path: &Path, size: (usize, usize), fps: i32, microphone: bool) -> Result<Movie, String> {
        autoreleasepool(|_| unsafe {
            let url = NSURL::fileURLWithPath(&ns(path.to_str().ok_or("path")?));
            let mut err: *mut AnyObject = std::ptr::null_mut();
            let writer: Option<Retained<AnyObject>> = msg_send![class!(AVAssetWriter), assetWriterWithURL: &*url, fileType: &*ns("com.apple.quicktime-movie"), error: &mut err];
            let writer = writer.ok_or("couldn't create the recording")?;
            let (w, h) = (num(size.0 as i64), num(size.1 as i64));
            let (rate, expected) = (num((size.0 as f64 * size.1 as f64 * fps as f64 * BITS) as i64), num(fps as i64));
            let compression = dict(&[(key(AVVideoAverageBitRateKey), &rate), (key(AVVideoExpectedSourceFrameRateKey), &expected)]);
            let color = dict(&[
                (key(AVVideoColorPrimariesKey), key(AVVideoColorPrimaries_ITU_R_709_2).as_ref()),
                (key(AVVideoTransferFunctionKey), key(AVVideoTransferFunction_ITU_R_709_2).as_ref()),
                (key(AVVideoYCbCrMatrixKey), key(AVVideoYCbCrMatrix_ITU_R_709_2).as_ref()),
            ]);
            let settings = dict(&[
                (key(AVVideoCodecKey), key(AVVideoCodecTypeHEVC).as_ref()),
                (key(AVVideoWidthKey), &w),
                (key(AVVideoHeightKey), &h),
                (key(AVVideoCompressionPropertiesKey), &compression),
                (key(AVVideoColorPropertiesKey), &color),
            ]);
            let input = |media: &str, settings: &AnyObject| -> Retained<AnyObject> {
                let i: Retained<AnyObject> = msg_send![class!(AVAssetWriterInput), assetWriterInputWithMediaType: &*ns(media), outputSettings: settings];
                let _: () = msg_send![&i, setExpectsMediaDataInRealTime: true];
                let _: () = msg_send![&writer, addInput: &*i];
                i
            };
            let aac = |channels: i64, rate: i64| dict(&[
                (&ns("AVFormatIDKey"), &num(AAC)),
                (&ns("AVSampleRateKey"), &num(48_000)),
                (&ns("AVNumberOfChannelsKey"), &num(channels)),
                (&ns("AVEncoderBitRateKey"), &num(rate)),
            ]);
            let video = input("vide", &settings);
            let frames: Retained<AnyObject> = msg_send![class!(AVAssetWriterInputPixelBufferAdaptor), assetWriterInputPixelBufferAdaptorWithAssetWriterInput: &*video, sourcePixelBufferAttributes: std::ptr::null::<AnyObject>()];
            let system = input("soun", &aac(2, 256_000));
            let microphone = microphone.then(|| input("soun", &aac(1, 128_000)));
            let ok: Bool = msg_send![&writer, startWriting];
            if !ok.as_bool() { return Err("couldn't start writing the recording".into()) }
            let writer = Writer { writer, video, frames, system, microphone, first: None, last: None, done: false };
            let this = Sink::alloc().set_ivars(Ivars { writer: Mutex::new(writer) });
            Ok(Movie { sink: msg_send![super(this), init], queue: DispatchQueue::new("dev.vogel.clip.movie", None) })
        })
    }

    /// Takes `kind` samples from `stream`.
    pub fn listen(&self, stream: &SCStream, kind: SCStreamOutputType) -> Result<(), String> {
        unsafe { stream.addStreamOutput_type_sampleHandlerQueue_error(ProtocolObject::from_ref(&*self.sink), kind, Some(&self.queue)) }
            .map_err(|e| format!("recording output: {}", e.localizedDescription()))
    }

    /// Ends the movie now and waits for it to be written. Call it before stopping the
    /// streams, so the end is when the person stopped, not when ScreenCaptureKit did.
    pub fn finish(&self, timeout: Duration) -> Result<(), String> {
        let mut w = self.sink.ivars().writer.lock().unwrap();
        w.done = true;
        let end = host_now();
        // A still window sends no frames: show its last one until the end, or the movie
        // would stop at the last change.
        if let Some((at, frame)) = w.last.take() {
            w.last = Some((at, unsafe { Frame::keep(frame.0) }));
            w.show(frame.0, end);
        }
        let (tx, rx) = mpsc::channel();
        unsafe {
            if w.first.is_none() {
                let _: () = msg_send![&w.writer, cancelWriting];
                return Err("the window sent no picture".into());
            }
            let _: () = msg_send![&w.video, markAsFinished];
            let _: () = msg_send![&w.system, markAsFinished];
            if let Some(m) = &w.microphone { let _: () = msg_send![&**m, markAsFinished]; }
            let _: () = msg_send![&w.writer, endSessionAtSourceTime: end];
            let block = RcBlock::new(move || { let _ = tx.send(()); });
            let _: () = msg_send![&w.writer, finishWritingWithCompletionHandler: &*block];
            rx.recv_timeout(timeout).map_err(|_| "the recording didn't finish writing")?;
            let status: isize = msg_send![&w.writer, status];
            if status == WRITER_COMPLETED { return Ok(()) }
            let error: Option<Retained<NSError>> = msg_send![&w.writer, error];
            Err(error.map_or_else(|| format!("writing ended with status {status}"), |e| format!("recording failed: {}", e.localizedDescription())))
        }
    }
}
