package org.andy.framework.service

import android.content.Context
import android.media.AudioAttributes
import android.media.AudioFocusRequest
import android.media.AudioFormat
import android.media.AudioManager
import android.media.AudioRecord
import android.media.AudioRecordingConfiguration
import android.media.AudioTrack
import android.media.MediaRecorder
import android.os.Handler
import android.os.HandlerThread
import android.os.Process
import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import android.system.StructPollfd
import android.util.Log
import java.io.File
import java.io.FileDescriptor
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.locks.ReentrantLock
import kotlin.concurrent.withLock

/**
 * On-demand PCM FIFOs between the session's PipeWire (`libpipewire-module-pipe-tunnel`) and
 * Android audio (`AudioTrack` / `AudioRecord`).
 *
 * Design invariants:
 *   1. `org.andy.framework` shares a UID with `AndyImeBridgeService` (the active Android IME).
 *      Under Android's concurrent capture policy, an active `AudioRecord` held by the IME UID
 *      silences microphone capture in regular foreground Android apps (e.g. WhatsApp video/voice
 *      calls). Because PipeWire's `pipe-tunnel` opens `/run/andy/aaudio-source.pipe` at daemon
 *      startup and stops draining it when WirePlumber suspends the source node, blocking writes
 *      on the FIFO would leave `AudioRecord` active 24/7.
 *   2. Therefore `/data/andy/run/aaudio-source.pipe` is driven strictly with `O_NONBLOCK` +
 *      `Os.poll(POLLOUT)`: whenever WirePlumber suspends the PipeWire source (pipe buffer full,
 *      no Linux consumer draining within [SOURCE_IDLE_TIMEOUT_MS]) OR any other Android app /
 *      voice/VoIP call uses the microphone, `AudioRecord` is immediately stopped and released.
 *   3. Similarly, `/data/andy/run/aaudio-sink.pipe` uses `Os.poll(POLLIN)` and releases both
 *      `AudioTrack` and `AudioFocus` after [SINK_IDLE_TIMEOUT_MS] of silence so idle sessions
 *      consume zero audio DSP power and never hold stale `AudioFocus` over Android apps.
 */
class AudioFifoBridge(private val context: Context) {
    companion object {
        private const val TAG = "AndyAudioBridge"
        const val SINK_FIFO_PATH = "/data/andy/run/aaudio-sink.pipe"
        const val SOURCE_FIFO_PATH = "/data/andy/run/aaudio-source.pipe"
        private const val SAMPLE_RATE_HZ = 48_000
        private const val SINK_CHUNK_BYTES = 2048   // 512 stereo S16LE frames (~10.67 ms)
        private const val SOURCE_CHUNK_BYTES = 1024 // 512 mono S16LE frames (~10.67 ms)
        private const val SINK_IDLE_TIMEOUT_MS = 1500
        private const val SOURCE_IDLE_TIMEOUT_MS = 180
        private const val DUCK_VOLUME = 0.20f
    }

    private val running = AtomicBoolean(false)
    private val trackLock = Any()
    private val sourceStateLock = ReentrantLock()
    private val sourceStateCond = sourceStateLock.newCondition()
    @Volatile private var preempted = false
    @Volatile private var ducked = false
    @Volatile private var activeTrack: AudioTrack? = null
    @Volatile private var activeRecordSessionId: Int = -1
    @Volatile private var otherAndroidAppRecording = false
    @Volatile private var voiceCallActive = false
    @Volatile private var wakePipeRead: FileDescriptor? = null
    @Volatile private var wakePipeWrite: FileDescriptor? = null
    private var sinkThread: Thread? = null
    private var sourceThread: Thread? = null
    private var callbackThread: HandlerThread? = null
    private var callbackHandler: Handler? = null
    private var recordingCallback: AudioManager.AudioRecordingCallback? = null
    private var modeChangedListener: AudioManager.OnModeChangedListener? = null

    private fun signalSourceStateChanged() {
        sourceStateLock.withLock { sourceStateCond.signalAll() }
    }

    private fun awaitSourceStateChange(timeoutMs: Long = 0L) {
        sourceStateLock.withLock {
            if (!running.get()) return
            if (timeoutMs > 0L) {
                sourceStateCond.await(timeoutMs, TimeUnit.MILLISECONDS)
            } else {
                sourceStateCond.await()
            }
        }
    }

    fun start() {
        if (!running.compareAndSet(false, true)) return
        ensureFifo(SINK_FIFO_PATH)
        ensureFifo(SOURCE_FIFO_PATH)
        runCatching {
            val pipe = Os.pipe()
            Os.fcntlInt(pipe[0], OsConstants.F_SETFL, OsConstants.O_NONBLOCK)
            Os.fcntlInt(pipe[1], OsConstants.F_SETFL, OsConstants.O_NONBLOCK)
            wakePipeRead = pipe[0]
            wakePipeWrite = pipe[1]
        }.onFailure {
            Log.w(TAG, "Failed to create self-pipe for audio bridge wake: ${it.message}")
        }

        val cbThread = HandlerThread("andy-aaudio-cb").apply { start() }
        callbackThread = cbThread
        val cbHandler = Handler(cbThread.looper)
        callbackHandler = cbHandler

        val am = context.getSystemService(AudioManager::class.java)
        if (am != null) {
            voiceCallActive = isVoiceCallMode(am.mode)
            val cb = object : AudioManager.AudioRecordingCallback() {
                override fun onRecordingConfigChanged(configs: List<AudioRecordingConfiguration>) {
                    val mySession = activeRecordSessionId
                    otherAndroidAppRecording = configs.any { cfg ->
                        mySession <= 0 || cfg.clientAudioSessionId != mySession
                    }
                    signalSourceStateChanged()
                }
            }
            recordingCallback = cb
            runCatching {
                am.registerAudioRecordingCallback(cb, cbHandler)
                val initial = am.activeRecordingConfigurations
                otherAndroidAppRecording = initial.isNotEmpty()
            }
            val modeCb = AudioManager.OnModeChangedListener { mode ->
                voiceCallActive = isVoiceCallMode(mode)
                signalSourceStateChanged()
            }
            modeChangedListener = modeCb
            runCatching {
                am.addOnModeChangedListener({ r -> cbHandler.post(r) }, modeCb)
            }
        }

        sinkThread = Thread({ runSinkLoop() }, "andy-aaudio-sink").apply {
            isDaemon = true
            priority = Thread.MAX_PRIORITY
            start()
        }
        sourceThread = Thread({ runSourceLoop() }, "andy-aaudio-source").apply {
            isDaemon = true
            start()
        }
    }

    fun stop() {
        if (!running.compareAndSet(true, false)) return
        val am = context.getSystemService(AudioManager::class.java)
        recordingCallback?.let { cb ->
            runCatching { am?.unregisterAudioRecordingCallback(cb) }
        }
        recordingCallback = null
        modeChangedListener?.let { cb ->
            runCatching { am?.removeOnModeChangedListener(cb) }
        }
        modeChangedListener = null
        signalSourceStateChanged()
        wakePipeWrite?.let { w ->
            runCatching { Os.write(w, byteArrayOf(1), 0, 1) }
        }
        // Unblock any thread parked in kernel fifo_open().
        runCatching { Os.close(Os.open(SINK_FIFO_PATH, OsConstants.O_WRONLY or OsConstants.O_NONBLOCK, 0)) }
        runCatching { Os.close(Os.open(SOURCE_FIFO_PATH, OsConstants.O_RDONLY or OsConstants.O_NONBLOCK, 0)) }
        val st = sinkThread
        val src = sourceThread
        st?.interrupt()
        src?.interrupt()
        runCatching { st?.join(1500L) }
        runCatching { src?.join(1500L) }
        sinkThread = null
        sourceThread = null
        runCatching { callbackThread?.quitSafely() }
        callbackThread = null
        callbackHandler = null
        wakePipeRead?.let { runCatching { Os.close(it) } }
        wakePipeWrite?.let { runCatching { Os.close(it) } }
        wakePipeRead = null
        wakePipeWrite = null
    }

    private fun ensureFifo(path: String) {
        try {
            val file = File(path)
            file.parentFile?.mkdirs()
            val st = runCatching { Os.lstat(path) }.getOrNull()
            if (st != null && !OsConstants.S_ISFIFO(st.st_mode)) {
                file.delete()
            }
            if (runCatching { Os.lstat(path) }.getOrNull() == null) {
                Os.mkfifo(path, 438) // 0666
            }
            Os.chmod(path, 438)
        } catch (e: ErrnoException) {
            if (e.errno != OsConstants.EEXIST) {
                Log.e(TAG, "Failed to prepare audio FIFO $path", e)
            }
        } catch (e: Exception) {
            Log.e(TAG, "Unexpected error preparing audio FIFO $path", e)
        }
    }

    private fun isVoiceCallMode(mode: Int): Boolean =
        mode == AudioManager.MODE_IN_CALL ||
            mode == AudioManager.MODE_IN_COMMUNICATION ||
            mode == AudioManager.MODE_RINGTONE

    private fun isVoiceCallActive(am: AudioManager?): Boolean =
        voiceCallActive || isVoiceCallMode(am?.mode ?: AudioManager.MODE_NORMAL)

    private fun pollSingle(fd: FileDescriptor, events: Int, timeoutMs: Int): Int {
        val wakeFd = wakePipeRead
        val pfd = StructPollfd().apply {
            this.fd = fd
            this.events = events.toShort()
        }
        val pfds = if (wakeFd != null) {
            arrayOf(
                pfd,
                StructPollfd().apply {
                    this.fd = wakeFd
                    this.events = OsConstants.POLLIN.toShort()
                },
            )
        } else {
            arrayOf(pfd)
        }
        val rc = Os.poll(pfds, timeoutMs)
        if (rc <= 0) return 0
        if (pfds.size > 1 && (pfds[1].revents.toInt() and (OsConstants.POLLIN or OsConstants.POLLHUP or OsConstants.POLLERR)) != 0) {
            return -1
        }
        return pfd.revents.toInt() and 0xFFFF
    }

    private fun runSinkLoop() {
        runCatching { Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO) }
        val audioManager = context.getSystemService(AudioManager::class.java)
        val focusListener = AudioManager.OnAudioFocusChangeListener { change ->
            synchronized(trackLock) {
                when (change) {
                    AudioManager.AUDIOFOCUS_LOSS,
                    AudioManager.AUDIOFOCUS_LOSS_TRANSIENT -> {
                        preempted = true
                        ducked = false
                        runCatching {
                            activeTrack?.pause()
                            activeTrack?.flush()
                        }
                    }
                    AudioManager.AUDIOFOCUS_LOSS_TRANSIENT_CAN_DUCK -> {
                        ducked = true
                        runCatching { activeTrack?.setVolume(DUCK_VOLUME) }
                    }
                    AudioManager.AUDIOFOCUS_GAIN -> {
                        preempted = false
                        ducked = false
                        runCatching {
                            activeTrack?.setVolume(1.0f)
                            activeTrack?.play()
                        }
                    }
                }
            }
        }

        val attrs = AudioAttributes.Builder()
            .setUsage(AudioAttributes.USAGE_MEDIA)
            .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
            .build()

        val focusReqBuilder = AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN)
            .setAudioAttributes(attrs)
            .setWillPauseWhenDucked(false)
        val focusHandler = callbackHandler
        if (focusHandler != null) {
            focusReqBuilder.setOnAudioFocusChangeListener(focusListener, focusHandler)
        } else {
            focusReqBuilder.setOnAudioFocusChangeListener(focusListener)
        }
        val focusReq = focusReqBuilder.build()

        val buf = ByteArray(SINK_CHUNK_BYTES)

        while (running.get()) {
            ensureFifo(SINK_FIFO_PATH)
            var fd: FileDescriptor? = null
            var track: AudioTrack? = null
            var hasFocus = false

            fun releaseTrack() {
                synchronized(trackLock) {
                    activeTrack = null
                    runCatching { track?.stop() }
                    runCatching { track?.release() }
                    track = null
                }
                if (hasFocus) {
                    runCatching { audioManager?.abandonAudioFocusRequest(focusReq) }
                    hasFocus = false
                }
            }

            try {
                // Blocks in kernel fifo_open (0% CPU) until PipeWire opens write end.
                val opened = Os.open(SINK_FIFO_PATH, OsConstants.O_RDONLY, 0)
                fd = opened
                var carryLen = 0
                while (running.get()) {
                    val timeout = if (track != null) SINK_IDLE_TIMEOUT_MS else -1
                    val revents = pollSingle(opened, OsConstants.POLLIN or OsConstants.POLLHUP, timeout)
                    if (revents < 0) break
                    if (revents == 0) {
                        // PipeWire sink suspended (no audio playing for 1.5s) -> release AudioTrack & focus!
                        releaseTrack()
                        continue
                    }
                    if ((revents and OsConstants.POLLHUP) != 0 && (revents and OsConstants.POLLIN) == 0) {
                        break
                    }
                    val n = Os.read(opened, buf, carryLen, buf.size - carryLen)
                    if (n <= 0) break
                    val total = carryLen + n
                    val aligned = total - (total % 4)
                    val rem = total - aligned

                    if (isVoiceCallActive(audioManager)) {
                        releaseTrack()
                        if (rem > 0 && aligned > 0) System.arraycopy(buf, aligned, buf, 0, rem)
                        carryLen = rem
                        continue
                    }

                    if (track == null) {
                        val minBuf = AudioTrack.getMinBufferSize(
                            SAMPLE_RATE_HZ,
                            AudioFormat.CHANNEL_OUT_STEREO,
                            AudioFormat.ENCODING_PCM_16BIT,
                        ).coerceAtLeast(SINK_CHUNK_BYTES * 2)

                        val focusRes = audioManager?.requestAudioFocus(focusReq)
                            ?: AudioManager.AUDIOFOCUS_REQUEST_GRANTED
                        hasFocus = focusRes == AudioManager.AUDIOFOCUS_REQUEST_GRANTED
                        preempted = !hasFocus

                        val created = AudioTrack.Builder()
                            .setAudioAttributes(attrs)
                            .setAudioFormat(
                                AudioFormat.Builder()
                                    .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                                    .setSampleRate(SAMPLE_RATE_HZ)
                                    .setChannelMask(AudioFormat.CHANNEL_OUT_STEREO)
                                    .build(),
                            )
                            .setBufferSizeInBytes(minBuf)
                            .setTransferMode(AudioTrack.MODE_STREAM)
                            .setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
                            .build()
                        synchronized(trackLock) {
                            track = created
                            activeTrack = created
                            if (!preempted) {
                                created.setVolume(if (ducked) DUCK_VOLUME else 1.0f)
                                created.play()
                            }
                        }
                    }

                    val currentTrack = track
                    if (!preempted && currentTrack != null && aligned > 0) {
                        synchronized(trackLock) {
                            if (!preempted && currentTrack.playState != AudioTrack.PLAYSTATE_PLAYING) {
                                currentTrack.play()
                            }
                        }
                        if (!preempted) {
                            currentTrack.write(buf, 0, aligned, AudioTrack.WRITE_BLOCKING)
                        }
                    }
                    if (rem > 0 && aligned > 0) {
                        System.arraycopy(buf, aligned, buf, 0, rem)
                    }
                    carryLen = rem
                }
            } catch (_: InterruptedException) {
                break
            } catch (e: Exception) {
                if (running.get()) {
                    Log.w(TAG, "Audio sink stream reset: ${e.message}")
                    runCatching { awaitSourceStateChange(250L) }
                }
            } finally {
                releaseTrack()
                fd?.let { runCatching { Os.close(it) } }
            }
        }
    }

    @Suppress("MissingPermission")
    private fun runSourceLoop() {
        runCatching { Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO) }
        val audioManager = context.getSystemService(AudioManager::class.java)
        val buf = ByteArray(SOURCE_CHUNK_BYTES)

        while (running.get()) {
            ensureFifo(SOURCE_FIFO_PATH)
            var fd: FileDescriptor? = null
            var record: AudioRecord? = null

            fun releaseRecord() {
                runCatching { record?.stop() }
                runCatching { record?.release() }
                record = null
                activeRecordSessionId = -1
            }

            try {
                // Blocks in kernel fifo_open until PipeWire opens read end, then switches to O_NONBLOCK
                // so a suspended PipeWire source node immediately parks AudioRecord once the 64 KiB
                // pipe buffer fills (instead of blocking inside write() with AudioRecord left active).
                val opened = Os.open(SOURCE_FIFO_PATH, OsConstants.O_WRONLY, 0)
                fd = opened
                Os.fcntlInt(opened, OsConstants.F_SETFL, OsConstants.O_WRONLY or OsConstants.O_NONBLOCK)

                val minBuf = AudioRecord.getMinBufferSize(
                    SAMPLE_RATE_HZ,
                    AudioFormat.CHANNEL_IN_MONO,
                    AudioFormat.ENCODING_PCM_16BIT,
                ).coerceAtLeast(SOURCE_CHUNK_BYTES * 2)

                while (running.get()) {
                    // Yield microphone immediately if any cellular/VoIP call is active or another
                    // Android app (e.g. WhatsApp, Recorder, Camera) is recording audio.
                    if (isVoiceCallActive(audioManager) || otherAndroidAppRecording) {
                        if (record != null) {
                            Log.i(TAG, "Releasing Linux mic capture so Android VoIP/app owns microphone")
                            releaseRecord()
                        }
                        sourceStateLock.withLock {
                            while (running.get() && (isVoiceCallActive(audioManager) || otherAndroidAppRecording)) {
                                sourceStateCond.await()
                            }
                        }
                        continue
                    }

                    // Wait for Linux PipeWire to actively drain the FIFO before opening or keeping AudioRecord.
                    val waitMs = if (record != null) SOURCE_IDLE_TIMEOUT_MS else -1
                    val revents = pollSingle(opened, OsConstants.POLLOUT or OsConstants.POLLERR, waitMs)
                    if (revents < 0) break
                    if (revents == 0) {
                        // No Linux client draining PipeWire source -> close AudioRecord (0 idle mic power, free mic for Android apps)
                        if (record != null) {
                            Log.i(TAG, "PipeWire mic consumer idle; releasing Android AudioRecord")
                            releaseRecord()
                        }
                        continue
                    }
                    if ((revents and (OsConstants.POLLERR or OsConstants.POLLHUP)) != 0) {
                        break
                    }

                    if (record == null) {
                        // Double-check active Android recordings right before acquiring AudioRecord.
                        val activeCfgs = runCatching { audioManager?.activeRecordingConfigurations }.getOrNull().orEmpty()
                        if (activeCfgs.isNotEmpty() || isVoiceCallActive(audioManager)) {
                            otherAndroidAppRecording = activeCfgs.isNotEmpty()
                            awaitSourceStateChange()
                            continue
                        }
                        val candidate = AudioRecord.Builder()
                            .setAudioSource(MediaRecorder.AudioSource.MIC)
                            .setAudioFormat(
                                AudioFormat.Builder()
                                    .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                                    .setSampleRate(SAMPLE_RATE_HZ)
                                    .setChannelMask(AudioFormat.CHANNEL_IN_MONO)
                                    .build(),
                            )
                            .setBufferSizeInBytes(minBuf)
                            .build()
                        if (candidate.state == AudioRecord.STATE_INITIALIZED) {
                            activeRecordSessionId = candidate.audioSessionId
                            candidate.startRecording()
                            record = candidate
                            Log.i(TAG, "Opened on-demand Android AudioRecord (session=${candidate.audioSessionId}) for active Linux consumer")
                        } else {
                            candidate.release()
                            awaitSourceStateChange(500L)
                            continue
                        }
                    }

                    val r = record?.read(buf, 0, buf.size) ?: -1
                    if (r > 0) {
                        try {
                            Os.write(opened, buf, 0, r)
                        } catch (e: ErrnoException) {
                            if (e.errno == OsConstants.EAGAIN) {
                                // Kernel FIFO just filled up; next pollSingle() will wait or park AudioRecord.
                                continue
                            }
                            throw e
                        }
                    } else if (r < 0) {
                        releaseRecord()
                        awaitSourceStateChange(250L)
                    }
                }
            } catch (_: InterruptedException) {
                break
            } catch (e: SecurityException) {
                Log.w(TAG, "AudioRecord permission missing; backing off: ${e.message}")
                if (running.get()) {
                    runCatching { awaitSourceStateChange(2000L) }
                }
            } catch (_: Exception) {
                if (running.get()) {
                    runCatching { awaitSourceStateChange(250L) }
                }
            } finally {
                releaseRecord()
                fd?.let { runCatching { Os.close(it) } }
            }
        }
    }
}
