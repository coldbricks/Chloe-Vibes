package com.ashairfoil.chloevibes

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.IBinder
import android.util.Log
import androidx.core.app.NotificationCompat
import androidx.core.content.ContextCompat

/**
 * Foreground service keeping audio capture alive across VR panel focus switches
 * and satisfying Android 14+ MediaProjection / Microphone foreground contracts.
 */
class AudioCaptureService : Service() {

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val app = application as ChloeVibesApplication
        when (intent?.action) {
            ACTION_START_PROJECTION -> {
                if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
                    app.onMediaProjectionFailed("System audio playback capture requires Android 10+")
                    stopSelf()
                    return START_NOT_STICKY
                }
                val resultCode = intent.getIntExtra(EXTRA_RESULT_CODE, 0)
                val resultData: Intent? = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    intent.getParcelableExtra(EXTRA_RESULT_DATA, Intent::class.java)
                } else {
                    @Suppress("DEPRECATION")
                    intent.getParcelableExtra(EXTRA_RESULT_DATA)
                }
                if (resultData == null) {
                    app.onMediaProjectionFailed("System audio permission data missing")
                    stopSelf()
                    return START_NOT_STICKY
                }
                try {
                    val notification = buildNotification("Listening to system audio")
                    startForeground(
                        NOTIFICATION_ID,
                        notification,
                        ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION
                    )
                    val manager = getSystemService(Context.MEDIA_PROJECTION_SERVICE) as? MediaProjectionManager
                    val projection = manager?.getMediaProjection(resultCode, resultData)
                    if (projection == null) {
                        app.onMediaProjectionFailed("System audio permission was not granted")
                        stopForegroundCompat()
                        stopSelf()
                    } else {
                        app.onMediaProjectionGranted(projection)
                    }
                } catch (e: Exception) {
                    Log.e("ChloeVibes", "Failed to start MediaProjection capture service", e)
                    app.onMediaProjectionFailed("System audio capture failed (${e.javaClass.simpleName})")
                    stopForegroundCompat()
                    stopSelf()
                }
            }

            ACTION_START_MICROPHONE -> {
                try {
                    val notification = buildNotification("Listening to microphone")
                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                        startForeground(
                            NOTIFICATION_ID,
                            notification,
                            ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
                        )
                    } else {
                        startForeground(NOTIFICATION_ID, notification)
                    }
                    app.onMicrophoneServiceReady()
                } catch (e: Exception) {
                    Log.e("ChloeVibes", "Failed to start microphone foreground service", e)
                    app.onMicrophoneServiceFailed("Microphone service unavailable (${e.javaClass.simpleName})")
                    stopForegroundCompat()
                    stopSelf()
                }
            }

            ACTION_STOP -> {
                stopForegroundCompat()
                stopSelf()
            }

            else -> {
                stopForegroundCompat()
                stopSelf()
            }
        }
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        stopForegroundCompat()
        super.onDestroy()
    }

    private fun stopForegroundCompat() {
        runCatching {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) {
                stopForeground(STOP_FOREGROUND_REMOVE)
            } else {
                @Suppress("DEPRECATION")
                stopForeground(true)
            }
        }
    }

    private fun buildNotification(statusText: String): Notification {
        ensureChannel()
        val openIntent = Intent(this, MainActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP
        }
        val pendingFlags = PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        val contentIntent = PendingIntent.getActivity(this, 0, openIntent, pendingFlags)
        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setSmallIcon(android.R.drawable.ic_btn_speak_now)
            .setContentTitle("Chloe Vibes")
            .setContentText(statusText)
            .setContentIntent(contentIntent)
            .setOngoing(true)
            .setSilent(true)
            .setPriority(NotificationCompat.PRIORITY_LOW)
            .build()
    }

    private fun ensureChannel() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val nm = getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager ?: return
            if (nm.getNotificationChannel(CHANNEL_ID) == null) {
                val channel = NotificationChannel(
                    CHANNEL_ID,
                    "Audio Capture",
                    NotificationManager.IMPORTANCE_LOW
                ).apply {
                    description = "Active while Chloe Vibes listens to audio"
                    setSound(null, null)
                    enableVibration(false)
                }
                nm.createNotificationChannel(channel)
            }
        }
    }

    companion object {
        private const val CHANNEL_ID = "chloevibes_audio_capture"
        private const val NOTIFICATION_ID = 4101
        private const val ACTION_START_PROJECTION = "com.ashairfoil.chloevibes.START_PROJECTION"
        private const val ACTION_START_MICROPHONE = "com.ashairfoil.chloevibes.START_MICROPHONE"
        private const val ACTION_STOP = "com.ashairfoil.chloevibes.STOP_CAPTURE_SERVICE"
        private const val EXTRA_RESULT_CODE = "result_code"
        private const val EXTRA_RESULT_DATA = "result_data"

        fun startMediaProjectionCapture(context: Context, resultCode: Int, resultData: Intent) {
            val intent = Intent(context, AudioCaptureService::class.java).apply {
                action = ACTION_START_PROJECTION
                putExtra(EXTRA_RESULT_CODE, resultCode)
                putExtra(EXTRA_RESULT_DATA, resultData)
            }
            ContextCompat.startForegroundService(context, intent)
        }

        fun startMicrophoneCapture(context: Context) {
            val intent = Intent(context, AudioCaptureService::class.java).apply {
                action = ACTION_START_MICROPHONE
            }
            ContextCompat.startForegroundService(context, intent)
        }

        fun stop(context: Context) {
            runCatching {
                context.stopService(Intent(context, AudioCaptureService::class.java))
            }
        }
    }
}
