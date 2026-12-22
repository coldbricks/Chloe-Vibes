package com.ashairfoil.chloevibes

/** Keep the phone orientation policy while opening Horizon panels in landscape. */
internal object WindowPresentationPolicy {
    private const val HORIZON_OS = "horizonos.software.horizon_os"
    private const val STANDALONE_VR = "oculus.hardware.standalone_vr"

    fun prefersLandscape(hasSystemFeature: (String) -> Boolean): Boolean =
        hasSystemFeature(HORIZON_OS) || hasSystemFeature(STANDALONE_VR)

    /**
     * Horizon OS mixes app playback in media.has with no output-mix effects tap,
     * leaving Visualizer(0) frozen on a static buffer. System audio on Quest
     * must use AudioPlaybackCapture via MediaProjection.
     */
    fun requiresPlaybackCaptureForSystemAudio(hasSystemFeature: (String) -> Boolean): Boolean =
        prefersLandscape(hasSystemFeature)
}
