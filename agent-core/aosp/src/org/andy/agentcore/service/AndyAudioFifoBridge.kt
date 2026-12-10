package org.andy.agentcore.service

import android.content.Context
import android.media.AudioAttributes
import android.media.AudioFocusRequest
import android.media.AudioFormat
import android.media.AudioManager
import android.media.AudioRecord
import android.media.AudioTrack
import android.media.MediaRecorder
import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import android.util.Log
import java.io.File
import java.io.FileInputStream
import java.io.FileOutputStream
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Low-latency PCM FIFO bridge connecting Linux PipeWire (`libpipewire-module-pipe-tunnel`)
 * to Android AudioFlinger FastMixer (`AudioTrack.PERFORMANCE_MODE_LOW_LATENCY`) with automatic
 * VoLTE / cellular call preemption and transient ducking via `AudioFocusRequest`.
 *
 * FIFOs inside `/data/andy/run` (bind-mounted at `/run/andy` inside Arch Linux ARM):
 *   - `/data/andy/run/aaudio-sink.pipe`   (S16LE, 48000 Hz, 2ch stereo playback)
 *   - `/data/andy/run/aaudio-source.pipe` (S16LE, 48000 Hz, 1ch mono capture; opens AudioRecord
 *                                          strictly on demand so idle mic indicator stays off)
 */
class AndyAudioFifoBridge(private val context: Context) {
    companion object {
        private const val TAG = "AndyAudioBridge"
        const val SINK_FIFO_PATH = "/data/andy/run/aaudio-sink.pipe"
        const val SOURCE_FIFO_PATH = "/data/andy/run/aaudio-source.pipe"
        private const val SAMPLE_RATE_HZ = 48_000
        private const val SINK_CHUNK_BYTES = 2048 // 512 stereo S16LE frames (~10.67 ms)
        private const val SOURCE_CHUNK_BYTES = 1024 // 512 mono S16LE frames (~10.67 ms)
        private const val DUCK_VOLUME = 0.20f
    }

    private val running = AtomicBoolean(false)
    @Volatile private var preempted = false
    @Volatile private var ducked = false
    @Volatile private var activeTrack: AudioTrack? = null
    private var sinkThread: Thread? = null
    private var sourceThread: Thread? = null

    fun start() {
        if (!running.compareAndSet(false, true)) return
        ensureFifo(SINK_FIFO_PATH)
        ensureFifo(SOURCE_FIFO_PATH)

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
        runCatching { activeTrack?.stop() }
        runCatching { activeTrack?.release() }
        activeTrack = null
        sinkThread?.interrupt()
        sourceThread?.interrupt()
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
                Os.mkfifo(path, 438) // 0666, SELinux-isolated to andy_audio_fifo_file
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

    private fun isVoiceCallActive(am: AudioManager?): Boolean {
        val mode = am?.mode ?: AudioManager.MODE_NORMAL
        return mode == AudioManager.MODE_IN_CALL ||
            mode == AudioManager.MODE_IN_COMMUNICATION ||
            mode == AudioManager.MODE_RINGTONE
    }

    private fun runSinkLoop() {
        val audioManager = context.getSystemService(AudioManager::class.java)
        val focusListener = AudioManager.OnAudioFocusChangeListener { change ->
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

        val attrs = AudioAttributes.Builder()
            .setUsage(AudioAttributes.USAGE_MEDIA)
            .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
            .build()

        val focusReq = AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN)
            .setAudioAttributes(attrs)
            .setWillPauseWhenDucked(false)
            .setOnAudioFocusChangeListener(focusListener)
            .build()

        val buf = ByteArray(SINK_CHUNK_BYTES)

        while (running.get()) {
            ensureFifo(SINK_FIFO_PATH)
            var track: AudioTrack? = null
            var hasFocus = false
            try {
                // Blocks in kernel pipe_wait (0% CPU) until Linux PipeWire opens write end.
                FileInputStream(SINK_FIFO_PATH).use { fis ->
                    while (running.get()) {
                        val n = fis.read(buf)
                        if (n <= 0) break

                        if (isVoiceCallActive(audioManager)) {
                            // Drain FIFO silently during active VoLTE/cellular call so PipeWire
                            // clients never stall while earpiece/Bluetooth HFP owns the audio HAL.
                            val currentTrack = track
                            if (currentTrack != null && currentTrack.playState == AudioTrack.PLAYSTATE_PLAYING) {
                                runCatching { currentTrack.pause(); currentTrack.flush() }
                            }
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
                            track = created
                            activeTrack = created
                            if (!preempted) {
                                created.setVolume(if (ducked) DUCK_VOLUME else 1.0f)
                                created.play()
                            }
                        }

                        val currentTrack = track
                        if (!preempted && currentTrack != null) {
                            if (currentTrack.playState != AudioTrack.PLAYSTATE_PLAYING) {
                                currentTrack.play()
                            }
                            // Keep sample alignment even (4 bytes per stereo S16LE frame).
                            val aligned = n - (n % 4)
                            if (aligned > 0) {
                                currentTrack.write(buf, 0, aligned, AudioTrack.WRITE_BLOCKING)
                            }
                        }
                    }
                }
            } catch (_: InterruptedException) {
                break
            } catch (e: Exception) {
                if (running.get()) {
                    Log.w(TAG, "Audio sink stream reset: ${e.message}")
                    runCatching { Thread.sleep(250) }
                }
            } finally {
                activeTrack = null
                runCatching { track?.stop() }
                runCatching { track?.release() }
                if (hasFocus) {
                    runCatching { audioManager?.abandonAudioFocusRequest(focusReq) }
                }
            }
        }
    }

    @Suppress("MissingPermission")
    private fun runSourceLoop() {
        val audioManager = context.getSystemService(AudioManager::class.java)
        val buf = ByteArray(SOURCE_CHUNK_BYTES)
        val silence = ByteArray(SOURCE_CHUNK_BYTES)

        while (running.get()) {
            ensureFifo(SOURCE_FIFO_PATH)
            var record: AudioRecord? = null
            try {
                // Blocks in kernel fifo_open until a Linux app opens /run/andy/aaudio-source.pipe for reading.
                // AudioRecord is NOT created before then, keeping Android's mic indicator off at idle.
                FileOutputStream(SOURCE_FIFO_PATH).use { fos ->
                    val minBuf = AudioRecord.getMinBufferSize(
                        SAMPLE_RATE_HZ,
                        AudioFormat.CHANNEL_IN_MONO,
                        AudioFormat.ENCODING_PCM_16BIT,
                    ).coerceAtLeast(SOURCE_CHUNK_BYTES * 2)

                    while (running.get()) {
                        if (isVoiceCallActive(audioManager)) {
                            if (record != null) {
                                runCatching { record?.stop() }
                                runCatching { record?.release() }
                                record = null
                            }
                            fos.write(silence, 0, silence.size)
                            fos.flush()
                            Thread.sleep(10)
                            continue
                        }

                        if (record == null) {
                            val candidate = AudioRecord.Builder()
                                .setAudioSource(MediaRecorder.AudioSource.VOICE_COMMUNICATION)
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
                                candidate.startRecording()
                                record = candidate
                            } else {
                                candidate.release()
                                fos.write(silence, 0, silence.size)
                                fos.flush()
                                Thread.sleep(50)
                                continue
                            }
                        }

                        val r = record?.read(buf, 0, buf.size) ?: -1
                        if (r > 0) {
                            fos.write(buf, 0, r)
                            fos.flush()
                        } else {
                            Thread.sleep(5)
                        }
                    }
                }
            } catch (_: InterruptedException) {
                break
            } catch (e: SecurityException) {
                Log.w(TAG, "AudioRecord permission missing; backing off: ${e.message}")
                if (running.get()) {
                    runCatching { Thread.sleep(2000) }
                }
            } catch (_: Exception) {
                // Reader closed pipe (EPIPE) or AudioRecord unavailable; re-arm cleanly.
                if (running.get()) {
                    runCatching { Thread.sleep(100) }
                }
            } finally {
                runCatching { record?.stop() }
                runCatching { record?.release() }
            }
        }
    }
}
