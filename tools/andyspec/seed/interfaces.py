"""One-time authoring seed for spec/interfaces (kept for provenance; the YAML is authoritative)."""
from __future__ import annotations

S, I, B, F, O = "string", "int", "bool", "float", "object"


def m(desc, status="implemented", params=None, returns=None, api=None, perm=None, replaces=None, auth=None,
      errors=None, streaming=False, replaced_by=None, note=None, min_sdk=None):
    d = {"description": desc}
    if params:
        d["parameters"] = params
    if returns:
        d["returns"] = returns
    if streaming:
        d["streaming"] = True
    if errors:
        d["errors"] = errors
    if api:
        a = {"api": api}
        if perm:
            a["permission"] = perm
        if min_sdk:
            a["min_sdk"] = min_sdk
        if note:
            a["note"] = note
        d["android"] = a
    d["authorization"] = auth or "none"
    d["status"] = status
    if replaced_by:
        d["replaced_by"] = replaced_by
    if replaces:
        d["replaces"] = replaces
    return d


MON = "Streams state changes. The first reply carries the current state, every further reply one change."

IFACES = {
"org.andy.Telephony": dict(
  title="Cellular modem, voice calls and SMS",
  description="Telephony as provided by the Android telephony stack (one active subscription).\n"
              "andyd projects it onto ModemManager so that Linux dialers, SMS clients and\n"
              "status bars work unmodified.\n",
  android=["android.telephony.TelephonyManager", "android.telephony.SubscriptionManager", "android.telephony.SmsManager",
           "android.telecom.TelecomManager", "android.telecom.InCallService", "android.provider.Telephony"],
  linux=[{"kind": "dbus", "name": "org.freedesktop.ModemManager1", "standard": "ModemManager 1.24"},
         {"kind": "dbus", "name": "org.mobian_project.CallAudio", "standard": "callaudiod 0.1"}],
  types={
    "RegistrationState": {"enum": ["idle", "home", "searching", "denied", "unknown", "roaming"]},
    "CallState": {"enum": ["unknown", "dialing", "ringing_out", "ringing_in", "active", "held", "waiting", "terminated"]},
    "CallDirection": {"enum": ["incoming", "outgoing"]},
    "Call": {"fields": {"id": I, "number": S, "direction": "CallDirection", "state": "CallState", "startedUsec": "?int"}},
    "ModemState": {"fields": {"present": B, "simReady": B, "operatorName": S, "operatorCode": S, "registration": "RegistrationState",
                              "accessTechnology": S, "signalQuality": I, "mobileData": B, "dataRoaming": B, "airplaneMode": B,
                              "ownNumber": "?string", "imei": "?string", "calls": "[]Call"}},
    "Sms": {"fields": {"id": I, "number": S, "text": S, "timestampUsec": I, "incoming": B}},
    "Event": {"fields": {"modem": "?ModemState", "sms": "?Sms"}},
  },
  methods={
    "GetState": m("Returns the modem, registration, data and call state.", returns={"state": "ModemState"},
                  api=["android.telephony.TelephonyManager#getServiceState", "android.telephony.TelephonyManager#getSignalStrength",
                       "android.telephony.TelephonyManager#isDataEnabled", "android.telecom.TelecomManager#isInCall"],
                  perm=["android.permission.READ_PRIVILEGED_PHONE_STATE"], replaces="phone.modem.status"),
    "SetMobileData": m("Enables or disables mobile data on the default data subscription.", params={"enabled": B},
                       api=["android.telephony.TelephonyManager#setDataEnabledForReason"], perm=["android.permission.MODIFY_PHONE_STATE"],
                       replaces="phone.modem.data_set"),
    "SetDataRoaming": m("Allows or forbids data while roaming.", params={"enabled": B},
                        api=["android.telephony.TelephonyManager#setDataRoamingEnabled"], perm=["android.permission.MODIFY_PHONE_STATE"],
                        replaces="phone.modem.roaming_set"),
    "SetAirplaneMode": m("Switches all radios off or back on.", params={"enabled": B},
                         api=["android.net.ConnectivityManager#setAirplaneMode"], perm=["android.permission.NETWORK_SETTINGS"],
                         replaces="phone.airplane.set"),
    "Dial": m("Places an outgoing voice call.", params={"number": S}, returns={"call": "Call"}, errors=["NoService", "InvalidNumber"],
              api=["android.telecom.TelecomManager#placeCall"], perm=["android.permission.CALL_PRIVILEGED"], replaces="phone.call.place"),
    "Answer": m("Answers the ringing call.", errors=["NoSuchCall"], api=["android.telecom.Call#answer"], replaces="phone.call.answer"),
    "HangUp": m("Ends every active, held and ringing call.", api=["android.telecom.Call#disconnect"], replaces="phone.call.hangup"),
    "SetCallAudio": m("Sets microphone mute and speakerphone routing for the active call.", params={"muted": "?bool", "speaker": "?bool"},
                      api=["android.telecom.InCallService#setMuted", "android.telecom.InCallService#setAudioRoute"],
                      replaces="phone.call.audio"),
    "SendDtmf": m("Plays DTMF tones on the active call.", params={"digits": S}, errors=["NoSuchCall"],
                  api=["android.telecom.Call#playDtmfTone", "android.telecom.Call#stopDtmfTone"], replaces="phone.call.dtmf"),
    "SendSms": m("Sends a text message (multipart when needed).", params={"number": S, "text": S}, returns={"sms": "Sms"},
                 errors=["NoService"], api=["android.telephony.SmsManager#sendMultipartTextMessage"],
                 perm=["android.permission.SEND_SMS"], replaces="phone.sms.send"),
    "ListSms": m("Returns the most recent messages from the SMS provider, newest first.", params={"limit": "?int"},
                 returns={"messages": "[]Sms"}, api=["android.provider.Telephony.Sms#CONTENT_URI"],
                 perm=["android.permission.READ_SMS"], replaces="phone.sms.list"),
    "Monitor": m(MON, streaming=True, returns={"event": "Event"},
                 api=["android.telephony.TelephonyCallback", "android.telecom.InCallService",
                      "android.provider.Telephony.Sms.Intents#SMS_RECEIVED_ACTION"]),
    "GetSmsDiagnostics": m("Debug dump of SIM message storage.", status="deprecated", replaces="phone.sms.diag"),
  },
  errors={"NoService": {"description": "No registered network or no active subscription."},
          "InvalidNumber": {"description": "The number cannot be dialled."},
          "NoSuchCall": {"description": "There is no call in a state the method applies to."}},
),
"org.andy.Network": dict(
  title="Wi-Fi, connectivity and tethering",
  description="Network connectivity as managed by Android ConnectivityService and WifiService.\n"
              "andyd projects it onto NetworkManager; DNS changes are forwarded to the\n"
              "supervisor, which owns resolv.conf inside the session namespace.\n",
  android=["android.net.wifi.WifiManager", "android.net.ConnectivityManager", "android.net.TetheringManager", "android.net.LinkProperties"],
  linux=[{"kind": "dbus", "name": "org.freedesktop.NetworkManager", "standard": "NetworkManager 1.52"}],
  types={
    "Security": {"enum": ["open", "wep", "wpa_psk", "sae", "eap", "owe"]},
    "AccessPoint": {"fields": {"ssid": S, "bssid": S, "frequencyMhz": I, "strength": I, "security": "Security", "saved": B}},
    "WifiState": {"fields": {"enabled": B, "connected": B, "ssid": "?string", "bssid": "?string", "ipv4": "?string",
                             "accessPoints": "[]AccessPoint", "saved": "[]string"}},
    "TetherMode": {"enum": ["wifi", "usb", "bluetooth"]},
    "Tethering": {"fields": {"enabled": "[]TetherMode", "supported": "[]TetherMode"}},
    "Event": {"fields": {"wifi": "?WifiState", "dnsServers": "?[]string"}},
  },
  methods={
    "SetWifiEnabled": m("Turns the Wi-Fi radio on or off.", params={"enabled": B}, api=["android.net.wifi.WifiManager#setWifiEnabled"],
                        perm=["android.permission.NETWORK_SETTINGS"], replaces="phone.wifi.set"),
    "Scan": m("Starts a scan and returns the current scan results.", returns={"accessPoints": "[]AccessPoint"},
              api=["android.net.wifi.WifiManager#startScan", "android.net.wifi.WifiManager#getScanResults"],
              perm=["android.permission.ACCESS_FINE_LOCATION"], replaces="phone.wifi.scan"),
    "Connect": m("Connects to a network, saving it when credentials are given.", params={"ssid": S, "psk": "?string", "security": "?Security"},
                 errors=["AuthenticationFailed", "NotFound"], api=["android.net.wifi.WifiManager#connect", "android.net.wifi.WifiConfiguration"],
                 perm=["android.permission.NETWORK_SETTINGS"], replaces="phone.wifi.connect"),
    "Disconnect": m("Disconnects from the current network.", api=["android.net.wifi.WifiManager#disconnect"], replaces="phone.wifi.disconnect"),
    "Forget": m("Removes a saved network.", params={"ssid": S}, errors=["NotFound"],
                api=["android.net.wifi.WifiManager#forget"], perm=["android.permission.NETWORK_SETTINGS"], replaces="phone.wifi.forget"),
    "GetTethering": m("Returns active and supported tethering modes.", returns={"tethering": "Tethering"},
                      api=["android.net.TetheringManager#getTetherableWifiRegexs"], perm=["android.permission.TETHER_PRIVILEGED"],
                      replaces="phone.tether.status"),
    "SetTethering": m("Starts or stops tethering on one link.", params={"mode": "TetherMode", "enabled": B},
                      api=["android.net.TetheringManager#startTethering", "android.net.TetheringManager#stopTethering"],
                      perm=["android.permission.TETHER_PRIVILEGED"], replaces="phone.tether.set"),
    "Monitor": m(MON, streaming=True, returns={"event": "Event"},
                 api=["android.net.ConnectivityManager#registerDefaultNetworkCallback", "android.net.wifi.WifiManager#SCAN_RESULTS_AVAILABLE_ACTION"]),
  },
  errors={"AuthenticationFailed": {"description": "The access point rejected the credentials."},
          "NotFound": {"description": "No such network."}},
),
"org.andy.Bluetooth": dict(
  title="Bluetooth adapter",
  description="Bluetooth state from the Android Bluetooth stack, projected onto BlueZ.\n"
              "Pairing and profiles stay in Android; Linux sees adapter and device state.\n",
  android=["android.bluetooth.BluetoothManager", "android.bluetooth.BluetoothAdapter", "android.bluetooth.BluetoothDevice"],
  linux=[{"kind": "dbus", "name": "org.bluez", "standard": "BlueZ 5.83"}],
  types={"Device": {"fields": {"address": S, "name": S, "paired": B, "connected": B, "batteryPercent": "?int"}},
         "State": {"fields": {"powered": B, "name": S, "address": S, "discovering": B, "devices": "[]Device"}},
         "Event": {"fields": {"state": "State"}}},
  methods={
    "SetPowered": m("Turns the adapter on or off.", params={"powered": B}, api=["android.bluetooth.BluetoothAdapter#enable", "android.bluetooth.BluetoothAdapter#disable"],
                    perm=["android.permission.BLUETOOTH_PRIVILEGED"], replaces="phone.bt.set"),
    "Monitor": m(MON, streaming=True, returns={"event": "Event"}, api=["android.bluetooth.BluetoothAdapter#ACTION_STATE_CHANGED"]),
  },
),
"org.andy.Power": dict(
  title="Battery, power profiles and system power state",
  description="Battery and power state from Android BatteryManager/PowerManager, projected\n"
              "onto UPower and the logind Manager power methods.\n",
  android=["android.os.BatteryManager", "android.os.PowerManager"],
  linux=[{"kind": "dbus", "name": "org.freedesktop.UPower", "standard": "UPower 1.90"},
         {"kind": "dbus", "name": "org.freedesktop.login1.Manager", "standard": "systemd 258"}],
  types={"ChargeState": {"enum": ["unknown", "charging", "discharging", "empty", "fully_charged", "pending_charge", "pending_discharge"]},
         "Battery": {"fields": {"present": B, "percentage": F, "state": "ChargeState", "pluggedIn": B, "timeToEmptySec": I,
                                "timeToFullSec": I, "temperatureCelsius": "?float", "voltage": "?float"}},
         "Event": {"fields": {"battery": "Battery"}}},
  methods={
    "GetBattery": m("Returns the battery state.", returns={"battery": "Battery"}, api=["android.os.BatteryManager#getIntProperty"]),
    "GetPowerSave": m("Returns whether battery saver is on.", returns={"enabled": B}, api=["android.os.PowerManager#isPowerSaveMode"],
                      replaces="phone.powersave.get"),
    "SetPowerSave": m("Turns battery saver on or off.", params={"enabled": B}, api=["android.os.PowerManager#setPowerSaveModeEnabled"],
                      perm=["android.permission.POWER_SAVER"], replaces="phone.powersave.set"),
    "Reboot": m("Reboots the device.", status="planned", auth="confirm", api=["android.os.PowerManager#reboot"], perm=["android.permission.REBOOT"]),
    "PowerOff": m("Shuts the device down.", status="planned", auth="confirm", api=["android.os.PowerManager#shutdown"], perm=["android.permission.REBOOT"]),
    "Monitor": m(MON, streaming=True, returns={"event": "Event"}, api=["android.content.Intent#ACTION_BATTERY_CHANGED"]),
  },
),
"org.andy.Display": dict(
  title="Panel brightness, orientation and output transform",
  description="Panel state owned by Android DisplayManager/WindowManager. Brightness is\n"
              "projected onto logind Session.SetBrightness, the accelerometer onto\n"
              "iio-sensor-proxy.\n",
  android=["android.hardware.display.DisplayManager", "android.provider.Settings.System", "android.view.Surface"],
  linux=[{"kind": "dbus", "name": "org.freedesktop.login1.Session", "standard": "systemd 258"},
         {"kind": "dbus", "name": "net.hadess.SensorProxy", "standard": "iio-sensor-proxy 3.7"}],
  types={"Orientation": {"enum": ["undefined", "normal", "bottom_up", "left_up", "right_up"]},
         "Transform": {"enum": ["normal", "rotate_90", "rotate_180", "rotate_270"]},
         "Brightness": {"fields": {"percent": I, "current": I, "max": I}},
         "AppOrientation": {"fields": {"appId": S, "orientation": "Orientation"}},
         "Event": {"fields": {"brightness": "?Brightness", "orientation": "?Orientation", "appOrientation": "?AppOrientation"}}},
  methods={
    "SetBrightness": m("Sets panel brightness in percent of the panel range.", params={"percent": I}, returns={"brightness": "Brightness"},
                       api=["android.provider.Settings.System#SCREEN_BRIGHTNESS"], perm=["android.permission.WRITE_SETTINGS"],
                       replaces="phone.brightness.set"),
    "SetTransform": m("Sets the transform applied to the session output.", params={"transform": "Transform"},
                      api=["android.view.Surface#ROTATION_0"], replaces="phone.display.set_transform"),
    "Monitor": m(MON, streaming=True, returns={"event": "Event"},
                 api=["android.hardware.display.DisplayManager#registerDisplayListener", "android.hardware.SensorManager#registerListener"]),
  },
),
"org.andy.Sensors": dict(
  title="Motion and environment sensors",
  description="Sensors from Android SensorManager. A claim keeps the sensor running while\n"
              "the screen is on, matching the iio-sensor-proxy Claim/Release model.\n",
  android=["android.hardware.SensorManager"],
  linux=[{"kind": "dbus", "name": "net.hadess.SensorProxy", "standard": "iio-sensor-proxy 3.7"}],
  types={"Sensor": {"enum": ["accelerometer", "light", "proximity", "compass"]},
         "Readings": {"fields": {"hasAccelerometer": B, "orientation": S, "tilt": S, "hasLight": B, "lightLux": "?float",
                                 "hasProximity": B, "proximityNear": "?bool", "claimed": "[]Sensor"}}},
  methods={
    "GetReadings": m("Returns the latest readings of every available sensor.", returns={"readings": "Readings"},
                     api=["android.hardware.SensorManager#getDefaultSensor"], replaces="phone.sensor.get"),
    "Claim": m("Starts delivering a sensor; claims are counted per caller.", params={"sensor": "Sensor"},
               api=["android.hardware.SensorManager#registerListener"], replaces="phone.sensor.claim"),
    "Release": m("Drops a claim taken with Claim.", params={"sensor": "Sensor"}, api=["android.hardware.SensorManager#unregisterListener"]),
  },
),
"org.andy.Camera": dict(
  title="Cameras and torch",
  description="Camera2 devices and the flash torch. Frames reach Linux through the libcamera\n"
              "andy pipeline handler (dma-buf, no copies); this interface carries control.\n",
  android=["android.hardware.camera2.CameraManager", "android.hardware.camera2.CameraCharacteristics"],
  linux=[{"kind": "libcamera", "name": "PipelineHandlerAndy", "standard": "libcamera 0.5"},
         {"kind": "xdg", "name": "org.freedesktop.portal.Camera", "standard": "xdg-desktop-portal 1.20"}],
  types={"Facing": {"enum": ["front", "back", "external"]},
         "CameraInfo": {"fields": {"id": S, "facing": "Facing", "role": S, "sensorOrientation": I, "maxWidth": I, "maxHeight": I}},
         "Torch": {"fields": {"available": B, "enabled": B, "level": I, "maxLevel": I}},
         "Event": {"fields": {"torch": "Torch"}}},
  methods={
    "List": m("Returns every camera.", returns={"cameras": "[]CameraInfo"}, api=["android.hardware.camera2.CameraManager#getCameraIdList"],
              perm=["android.permission.CAMERA"], replaces="phone.camera.list"),
    "Capture": m("Captures one still image to a file in the session.", params={"camera": "?string"}, returns={"path": S},
                 api=["android.hardware.camera2.CameraDevice#createCaptureSession"], perm=["android.permission.CAMERA"],
                 replaces="phone.camera.capture"),
    "GetTorch": m("Returns torch state.", returns={"torch": "Torch"}, api=["android.hardware.camera2.CameraManager#getTorchStrengthLevel"],
                  replaces="phone.torch.get"),
    "SetTorch": m("Turns the torch on or off, optionally at a strength level.", params={"enabled": B, "level": "?int"},
                  api=["android.hardware.camera2.CameraManager#setTorchMode", "android.hardware.camera2.CameraManager#turnOnTorchWithStrengthLevel"],
                  replaces="phone.torch.set"),
    "Monitor": m(MON, streaming=True, returns={"event": "Event"}, api=["android.hardware.camera2.CameraManager#registerTorchCallback"]),
  },
),
"org.andy.Notifications": dict(
  title="Notifications",
  description="Bidirectional notifications. Android notifications appear to Linux through\n"
              "the Desktop Notifications protocol; Linux notifications are posted to the\n"
              "Android shade.\n",
  android=["android.service.notification.NotificationListenerService", "android.app.NotificationManager"],
  linux=[{"kind": "dbus", "name": "org.freedesktop.Notifications", "standard": "Desktop Notifications 1.3"}],
  types={"Action": {"fields": {"key": S, "label": S}},
         "Notification": {"fields": {"key": S, "app": S, "appName": S, "title": S, "body": S, "postedUsec": I, "urgency": "(low, normal, critical)",
                                     "actions": "[]Action", "ongoing": B}},
         "Event": {"fields": {"active": "[]Notification", "removed": "[]string"}}},
  methods={
    "List": m("Returns the active notifications.", returns={"notifications": "[]Notification"},
              api=["android.service.notification.NotificationListenerService#getActiveNotifications"], replaces="phone.notifications.list"),
    "Dismiss": m("Dismisses one notification.", params={"key": S}, errors=["NotFound"],
                 api=["android.service.notification.NotificationListenerService#cancelNotification"], replaces="phone.notifications.dismiss"),
    "Activate": m("Opens a notification (sends its content intent).", params={"key": S}, errors=["NotFound"],
                  api=["android.app.PendingIntent#send"], replaces="phone.notifications.open"),
    "InvokeAction": m("Invokes one action of a notification.", params={"key": S, "action": S}, errors=["NotFound"],
                      api=["android.app.Notification.Action"], replaces="phone.notifications.action"),
    "Post": m("Posts a notification from a session program to the Android shade.", params={"appName": S, "title": S, "body": S},
              returns={"key": S}, api=["android.app.NotificationManager#notify"], perm=["android.permission.POST_NOTIFICATIONS"],
              replaces="phone.notifications.post"),
    "Monitor": m(MON, streaming=True, returns={"event": "Event"},
                 api=["android.service.notification.NotificationListenerService#onNotificationPosted"]),
  },
  errors={"NotFound": {"description": "No notification with this key."}},
),
"org.andy.Apps": dict(
  title="Android applications",
  description="Android applications as seen by the Linux desktop: XDG desktop entries and\n"
              "icons are generated from the launcher activities, launching opens the app\n"
              "in its own Wayland window, URIs are handed to Android activities.\n",
  android=["android.content.pm.PackageManager", "android.app.ActivityManager", "android.content.Intent"],
  linux=[{"kind": "xdg", "name": "desktop-entry", "standard": "Desktop Entry Specification 1.5"},
         {"kind": "xdg", "name": "org.freedesktop.portal.OpenURI", "standard": "xdg-desktop-portal 1.20"}],
  types={"App": {"fields": {"package": S, "label": S, "launchable": B, "system": B, "versionName": S}},
         "Event": {"fields": {"apps": "[]App"}}},
  methods={
    "List": m("Returns installed applications.", returns={"apps": "[]App"}, api=["android.content.pm.PackageManager#getInstalledApplications"],
              perm=["android.permission.QUERY_ALL_PACKAGES"], replaces="phone.pkg.list"),
    "Launch": m("Starts the launcher activity of an app in a session window.", params={"package": S}, errors=["NotFound"],
                api=["android.content.pm.PackageManager#getLaunchIntentForPackage", "android.app.ActivityOptions#setLaunchDisplayId"],
                replaces="phone.app.launch"),
    "Stop": m("Force-stops an app.", params={"package": S}, errors=["NotFound", "Protected"],
              api=["android.app.ActivityManager#forceStopPackage"], perm=["android.permission.FORCE_STOP_PACKAGES"], replaces="phone.pkg.stop"),
    "GetIcon": m("Returns the app icon as PNG.", params={"package": S, "size": "?int"}, returns={"png": S},
                 errors=["NotFound"], api=["android.content.pm.PackageManager#getApplicationIcon"], replaces="phone.app.icon"),
    "OpenUri": m("Opens a URI (tel:, sms:, geo:, https:, ...) with the Android handler.", params={"uri": S, "mimeType": "?string", "package": "?string"},
                 errors=["NotFound"], api=["android.content.Intent#ACTION_VIEW"], replaces="phone.intent.send"),
    "Monitor": m(MON, streaming=True, returns={"event": "Event"}, api=["android.content.Intent#ACTION_PACKAGE_ADDED"]),
  },
  errors={"NotFound": {"description": "No such package or no handler."},
          "Protected": {"description": "The package is protected and cannot be stopped."}},
),
"org.andy.Input": dict(
  title="Text and input devices",
  description="Input into Android windows shown in the session.\n",
  android=["android.view.inputmethod.InputMethodManager", "android.hardware.input.InputManager"],
  linux=[{"kind": "wayland", "name": "zwp_input_method_v2", "standard": "wayland-protocols"}],
  methods={
    "TypeText": m("Commits text into the focused field of an app window.", params={"package": S, "text": S},
                  api=["android.view.inputmethod.InputConnection#commitText"], replaces="phone.vscreen.type"),
    "CreateDevice": m("Creates a virtual input device owned by the framework (uinput replacement).", status="planned",
                      params={"name": S, "kind": "(keyboard, pointer, touch)"}, returns={"id": I},
                      api=["android.hardware.input.InputManager#injectInputEvent"]),
  },
),
"org.andy.Clipboard": dict(
  title="Clipboard",
  description="Primary clipboard shared between the Wayland session and Android.\n"
              "Sensitive clips (ClipDescription.EXTRA_IS_SENSITIVE) never leave Android.\n",
  android=["android.content.ClipboardManager"],
  linux=[{"kind": "wayland", "name": "ext_data_control_v1", "standard": "wayland-protocols"}],
  methods={
    "Get": m("Returns the current clip as text.", returns={"text": "?string", "mimeType": "?string"},
             api=["android.content.ClipboardManager#getPrimaryClip"], replaces="phone.clipboard.get"),
    "Set": m("Replaces the clip.", params={"text": S, "mimeType": "?string"}, api=["android.content.ClipboardManager#setPrimaryClip"],
             replaces="phone.clipboard.set"),
  },
),
"org.andy.Contacts": dict(
  title="Contacts",
  description="Read access to the Android contacts provider.\n",
  android=["android.provider.ContactsContract"],
  types={"Contact": {"fields": {"id": I, "name": S, "phones": "[]string", "emails": "[]string"}}},
  methods={
    "Search": m("Finds contacts by name, number or e-mail.", params={"query": S, "limit": "?int"}, returns={"contacts": "[]Contact"},
                api=["android.provider.ContactsContract.CommonDataKinds.Phone#CONTENT_FILTER_URI"], perm=["android.permission.READ_CONTACTS"],
                replaces="phone.contacts.search"),
  },
),
"org.andy.Calendar": dict(
  title="Calendar",
  description="Events from the Android calendar provider.\n",
  android=["android.provider.CalendarContract"],
  types={"Event": {"fields": {"id": I, "title": S, "startUsec": I, "endUsec": I, "allDay": B, "location": "?string"}}},
  methods={
    "List": m("Returns events in a time range.", params={"fromUsec": "?int", "toUsec": "?int"}, returns={"events": "[]Event"},
              api=["android.provider.CalendarContract.Instances#CONTENT_URI"], perm=["android.permission.READ_CALENDAR"],
              replaces="phone.calendar.list"),
    "Create": m("Creates an event.", params={"title": S, "startUsec": I, "endUsec": "?int"}, returns={"id": I},
                api=["android.provider.CalendarContract.Events#CONTENT_URI"], perm=["android.permission.WRITE_CALENDAR"],
                replaces="phone.calendar.create"),
  },
),
"org.andy.Storage": dict(
  title="Shared storage",
  description="Android shared storage (/storage/emulated/0). The contract is a file system:\n"
              "the supervisor bind mounts shared storage into the session. The file\n"
              "methods remain until that mount is available.\n",
  android=["android.os.Environment", "android.os.storage.StorageManager"],
  linux=[{"kind": "dbus", "name": "org.freedesktop.UDisks2", "standard": "udisks 2.10"}],
  types={"Entry": {"fields": {"name": S, "directory": B, "size": I, "modifiedUsec": I}}},
  methods={
    "Mount": m("Makes shared storage available in the session at ~/Android.", status="planned",
               api=["android.os.storage.StorageManager#getStorageVolumes"], perm=["android.permission.MANAGE_EXTERNAL_STORAGE"]),
    "List": m("Lists a directory of shared storage.", params={"path": S}, returns={"entries": "[]Entry"}, status="deprecated",
              replaced_by="org.andy.Storage.Mount", api=["android.os.Environment#getExternalStorageDirectory"], replaces="phone.files.list"),
    "Read": m("Reads a file of shared storage.", params={"path": S}, returns={"content": S}, status="deprecated",
              replaced_by="org.andy.Storage.Mount", api=["android.os.Environment#getExternalStorageDirectory"], replaces="phone.files.read"),
    "Write": m("Writes a file of shared storage.", params={"path": S, "content": S}, status="deprecated",
               replaced_by="org.andy.Storage.Mount", api=["android.os.Environment#getExternalStorageDirectory"], replaces="phone.files.write"),
  },
),
"org.andy.Time": dict(
  title="Clock and alarms",
  description="Wall clock and alarm clock owned by Android.\n",
  android=["android.app.AlarmManager", "android.app.time.TimeManager", "android.provider.AlarmClock"],
  linux=[{"kind": "dbus", "name": "org.freedesktop.timedate1", "standard": "systemd 258"}],
  methods={
    "SetTime": m("Sets the wall clock (mediates settimeofday/clock_settime).", status="planned", params={"usec": I}, auth="confirm",
                 api=["android.app.time.TimeManager#setManualTime"], perm=["android.permission.SET_TIME"]),
    "SetAlarm": m("Creates an alarm in the Android clock app.", params={"hour": I, "minute": I, "label": "?string"},
                  api=["android.provider.AlarmClock#ACTION_SET_ALARM"], perm=["android.permission.SET_ALARM"], replaces="phone.alarm.set"),
  },
),
"org.andy.Audio": dict(
  title="Volume, ringer and media keys",
  description="Android audio policy state. PCM streams themselves flow through the\n"
              "PipeWire AAudio module, not through this interface.\n",
  android=["android.media.AudioManager", "android.app.NotificationManager"],
  linux=[{"kind": "pipewire", "name": "module-andy-aaudio", "standard": "PipeWire 1.4"},
         {"kind": "dbus", "name": "org.mpris.MediaPlayer2.Player", "standard": "MPRIS 2.2"}],
  types={"Stream": {"enum": ["music", "ring", "voice_call", "notification", "alarm"]},
         "RingerMode": {"enum": ["normal", "vibrate", "silent"]},
         "Ringer": {"fields": {"mode": "RingerMode", "doNotDisturb": B, "vibrateOnRing": B, "haptics": B}},
         "MediaKey": {"enum": ["play", "pause", "toggle", "next", "previous"]}},
  methods={
    "GetVolume": m("Returns a stream volume in percent.", params={"stream": "?Stream"}, returns={"percent": I, "muted": B},
                   api=["android.media.AudioManager#getStreamVolume"]),
    "SetVolume": m("Sets, raises, lowers or mutes a stream.", params={"stream": "?Stream", "percent": "?int", "step": "?(raise, lower, mute, unmute, toggle_mute)"},
                   returns={"percent": I, "muted": B}, api=["android.media.AudioManager#setStreamVolume", "android.media.AudioManager#adjustStreamVolume"],
                   replaces="phone.volume.adjust"),
    "GetRinger": m("Returns ringer and do-not-disturb state.", returns={"ringer": "Ringer"}, api=["android.media.AudioManager#getRingerMode"],
                   replaces="phone.ringer.get"),
    "SetRinger": m("Sets ringer mode and do-not-disturb.", params={"mode": "?RingerMode", "doNotDisturb": "?bool", "vibrateOnRing": "?bool", "haptics": "?bool"},
                   api=["android.media.AudioManager#setRingerModeInternal", "android.app.NotificationManager#setInterruptionFilter"],
                   perm=["android.permission.MANAGE_NOTIFICATIONS"], replaces="phone.ringer.set"),
    "SendMediaKey": m("Sends a media key to the active media session.", params={"key": "MediaKey"},
                      api=["android.media.AudioManager#dispatchMediaKeyEvent"], replaces="phone.media.control"),
  },
),
"org.andy.Theme": dict(
  title="Wallpaper and theme",
  description="Keeps the Android wallpaper and Material accent in step with the session theme.\n",
  android=["android.app.WallpaperManager", "android.content.om.OverlayManager", "android.provider.Settings.Secure"],
  methods={
    "SetWallpaper": m("Sets the Android wallpaper from a session file.", params={"path": S}, api=["android.app.WallpaperManager#setStream"],
                      perm=["android.permission.SET_WALLPAPER"], replaces="phone.wallpaper.set"),
    "Apply": m("Applies a named theme and accent colour.", params={"name": S, "accent": "?string"},
               api=["android.provider.Settings.Secure#THEME_CUSTOMIZATION_OVERLAY_PACKAGES"], perm=["android.permission.WRITE_SECURE_SETTINGS"],
               replaces="phone.theme.apply"),
  },
),
"org.andy.Auth": dict(
  title="User presence and biometrics",
  description="User confirmation backed by Android BiometricPrompt and a StrongBox/TEE key.\n"
              "The session PAM module and polkit agent use it; `authorization: confirm`\n"
              "methods of other interfaces are gated through it.\n",
  android=["android.hardware.biometrics.BiometricPrompt", "android.hardware.biometrics.BiometricManager", "android.security.keystore.KeyGenParameterSpec"],
  linux=[{"kind": "pam", "name": "pam_andy", "standard": "Linux-PAM 1.7"},
         {"kind": "dbus", "name": "net.reactivated.Fprint", "standard": "fprintd 1.94"}],
  types={"Biometrics": {"fields": {"available": B, "enrolled": I, "strong": B}}},
  methods={
    "Confirm": m("Asks the user to confirm with a strong biometric; returns a signature over the challenge.",
                 params={"title": S, "subtitle": "?string", "challenge": S}, returns={"signature": S, "publicKey": S},
                 errors=["Cancelled", "Unavailable"], api=["android.hardware.biometrics.BiometricPrompt#authenticate", "java.security.Signature"],
                 auth="confirm", replaces="phone.biometric.approve"),
    "GetBiometrics": m("Returns biometric availability.", returns={"biometrics": "Biometrics"},
                       api=["android.hardware.biometrics.BiometricManager#canAuthenticate"], replaces="phone.fingerprint.status"),
  },
  errors={"Cancelled": {"description": "The user dismissed the prompt."},
          "Unavailable": {"description": "No strong biometric is enrolled."}},
),
"org.andy.Location": dict(
  title="Location",
  description="Location from Android LocationManager, projected onto GeoClue.\n",
  android=["android.location.LocationManager"],
  linux=[{"kind": "dbus", "name": "org.freedesktop.GeoClue2", "standard": "GeoClue 2.7"}],
  types={"Fix": {"fields": {"latitude": F, "longitude": F, "accuracyM": F, "altitudeM": "?float", "timestampUsec": I}},
         "State": {"fields": {"available": B, "enabled": B, "gps": B, "fix": "?Fix"}}},
  methods={
    "GetState": m("Returns location availability and the last known fix.", returns={"state": "State"},
                  api=["android.location.LocationManager#getLastKnownLocation", "android.location.LocationManager#isLocationEnabled"],
                  perm=["android.permission.ACCESS_FINE_LOCATION"], replaces="phone.location.get"),
    "SetEnabled": m("Turns location services on or off.", params={"enabled": B}, api=["android.location.LocationManager#setLocationEnabledForUser"],
                    perm=["android.permission.WRITE_SECURE_SETTINGS"], replaces="phone.location.set"),
  },
),
"org.andy.Nfc": dict(
  title="NFC",
  description="NFC controller state.\n",
  android=["android.nfc.NfcAdapter"],
  linux=[{"kind": "dbus", "name": "org.neard", "standard": "neard 0.19"}],
  methods={
    "GetState": m("Returns NFC availability and state.", returns={"available": B, "enabled": B}, api=["android.nfc.NfcAdapter#isEnabled"],
                  replaces="phone.nfc.get"),
    "SetEnabled": m("Turns NFC on or off.", params={"enabled": B}, api=["android.nfc.NfcAdapter#enable", "android.nfc.NfcAdapter#disable"],
                    perm=["android.permission.WRITE_SECURE_SETTINGS"], replaces="phone.nfc.set"),
  },
),
"org.andy.Settings": dict(
  title="Android settings provider",
  description="Typed access to Settings.Global/Secure/System. Keys that weaken the\n"
              "platform (adb_enabled, enabled_accessibility_services, ...) are refused.\n",
  android=["android.provider.Settings"],
  types={"Namespace": {"enum": ["global", "secure", "system"]}},
  methods={
    "Get": m("Reads one key.", params={"namespace": "Namespace", "key": S}, returns={"value": "?string"},
             api=["android.provider.Settings.Global#getString"], replaces="phone.settings.get"),
    "Set": m("Writes one key.", params={"namespace": "Namespace", "key": S, "value": S}, errors=["Forbidden"],
             api=["android.provider.Settings.Global#putString"], perm=["android.permission.WRITE_SECURE_SETTINGS"], replaces="phone.settings.set"),
  },
  errors={"Forbidden": {"description": "The key is on the protected list."}},
),
"org.andy.System": dict(
  title="Device identity, platform state and audit log",
  description="Read-only facts about the device and the platform security state, and the\n"
              "audit log of privileged calls served by the framework component.\n",
  android=["android.os.Build", "android.provider.Settings.Global"],
  types={"Hardware": {"fields": {"manufacturer": S, "model": S, "device": S, "soc": S, "abis": "[]string", "sdk": I,
                                 "displays": "[]string", "cameras": I, "features": "[]string"}},
         "Security": {"fields": {"buildType": S, "buildTags": S, "verifiedBoot": S, "adbEnabled": B,
                                 "accessibilityServices": "[]string", "suPresent": B}},
         "AuditEntry": {"fields": {"seq": I, "timestampUsec": I, "caller": S, "method": S, "result": S, "hash": S}}},
  methods={
    "GetHardware": m("Returns device identity and hardware features.", returns={"hardware": "Hardware"},
                     api=["android.os.Build#MODEL", "android.content.pm.PackageManager#getSystemAvailableFeatures"], replaces="phone.hardware.info"),
    "GetSecurity": m("Returns the platform security state that andy enforces as invariants.", returns={"security": "Security"},
                     api=["android.os.Build#TYPE", "android.provider.Settings.Global#ADB_ENABLED"], replaces="phone.status"),
    "GetSnapshot": m("Returns the state of every interface in one reply (bar and widget start-up).", returns={"snapshot": O},
                     api=["android.os.Build#MODEL"], replaces="phone.system.snapshot"),
    "TailAudit": m("Returns the newest audit entries.", params={"limit": "?int"}, returns={"entries": "[]AuditEntry"},
                   api=["android.os.Build#MODEL"], note="The audit log is kept by the framework component itself.", replaces="phone.audit.tail"),
  },
),
}
