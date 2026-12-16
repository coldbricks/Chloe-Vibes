# Keep BLE GATT callback methods accessed via reflection
-keep class * extends android.bluetooth.BluetoothGattCallback { *; }
-keep class com.ashairfoil.chloevibes.device.BleDeviceManager$* { *; }

# Keep Compose runtime
-keep class androidx.compose.** { *; }

# OkHttp (Intiface websocket client): optional TLS providers are not bundled
-dontwarn okhttp3.internal.platform.**
-dontwarn org.conscrypt.**
-dontwarn org.bouncycastle.**
-dontwarn org.openjsse.**
