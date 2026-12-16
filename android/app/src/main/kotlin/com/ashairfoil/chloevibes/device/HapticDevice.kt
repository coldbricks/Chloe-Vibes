// ==========================================================================
// HapticDevice.kt -- Output backend abstraction
//
// Lets the audio pipeline drive either the built-in Lovense BLE backend
// (BleDeviceManager) or the Intiface/Buttplug backend (IntifaceDeviceManager)
// without knowing which one is active.
// ==========================================================================

package com.ashairfoil.chloevibes.device

interface HapticDevice {
    val connectionState: ConnectionState
    val connectedDeviceName: String?
    val isDualMotor: Boolean

    var onDeviceDiscovered: ((BleDeviceInfo) -> Unit)?
    var onConnectionStateChanged: ((ConnectionState) -> Unit)?

    fun startScan(): Boolean
    fun stopScan()
    fun getDiscoveredDevices(): List<BleDeviceInfo>
    fun connect(address: String): Boolean
    fun disconnect()

    fun setIntensity(level: Float)
    fun setDualIntensity(motor1: Float, motor2: Float)
    fun stopMotors()
}
