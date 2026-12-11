"""Seed spec/projections from the D-Bus inventory and the andyd sources (provenance only)."""
from __future__ import annotations

import re
from pathlib import Path

# andy operations that back each projected interface (state getter, mutators, monitor).
VIA = {
    "org.freedesktop.ModemManager1": ["org.andy.Telephony.GetState"],
    "org.freedesktop.ModemManager1.Modem": ["org.andy.Telephony.GetState", "org.andy.Telephony.Monitor"],
    "org.freedesktop.ModemManager1.Modem.Modem3gpp": ["org.andy.Telephony.GetState", "org.andy.Telephony.Monitor"],
    "org.freedesktop.ModemManager1.Modem.Simple": ["org.andy.Telephony.GetState"],
    "org.freedesktop.ModemManager1.Modem.Voice": ["org.andy.Telephony.GetState", "org.andy.Telephony.Monitor"],
    "org.freedesktop.ModemManager1.Modem.Messaging": ["org.andy.Telephony.ListSms", "org.andy.Telephony.Monitor"],
    "org.freedesktop.ModemManager1.Call": ["org.andy.Telephony.GetState", "org.andy.Telephony.Monitor"],
    "org.freedesktop.ModemManager1.Sms": ["org.andy.Telephony.ListSms"],
    "org.freedesktop.ModemManager1.Sim": ["org.andy.Telephony.GetState"],
    "org.freedesktop.NetworkManager": ["org.andy.Network.Monitor"],
    "org.freedesktop.NetworkManager.Device": ["org.andy.Network.Monitor"],
    "org.freedesktop.NetworkManager.Device.Wireless": ["org.andy.Network.Monitor"],
    "org.freedesktop.NetworkManager.AccessPoint": ["org.andy.Network.Scan", "org.andy.Network.Monitor"],
    "org.freedesktop.NetworkManager.Settings": ["org.andy.Network.Monitor"],
    "org.freedesktop.NetworkManager.Settings.Connection": ["org.andy.Network.Monitor"],
    "org.freedesktop.NetworkManager.Connection.Active": ["org.andy.Network.Monitor"],
    "org.freedesktop.UPower": ["org.andy.Power.Monitor"],
    "org.freedesktop.UPower.Device": ["org.andy.Power.GetBattery", "org.andy.Power.Monitor"],
    "net.hadess.SensorProxy": ["org.andy.Sensors.GetReadings", "org.andy.Display.Monitor"],
    "org.freedesktop.login1.Session": ["org.andy.Display.SetBrightness"],
    "org.bluez.Adapter1": ["org.andy.Bluetooth.Monitor"],
    "org.bluez.Device1": ["org.andy.Bluetooth.Monitor"],
    "org.bluez.Battery1": ["org.andy.Bluetooth.Monitor"],
    "org.freedesktop.Notifications": ["org.andy.Notifications.Monitor"],
    "org.mobian_project.CallAudio": ["org.andy.Telephony.SetCallAudio"],
}
MEMBER_VIA = {
    ("org.freedesktop.ModemManager1.Modem.Voice", "CreateCall"): ["org.andy.Telephony.Dial"],
    ("org.freedesktop.ModemManager1.Modem.Voice", "HangupAll"): ["org.andy.Telephony.HangUp"],
    ("org.freedesktop.ModemManager1.Call", "Start"): ["org.andy.Telephony.Dial"],
    ("org.freedesktop.ModemManager1.Call", "Accept"): ["org.andy.Telephony.Answer"],
    ("org.freedesktop.ModemManager1.Call", "Hangup"): ["org.andy.Telephony.HangUp"],
    ("org.freedesktop.ModemManager1.Call", "SendDtmf"): ["org.andy.Telephony.SendDtmf"],
    ("org.freedesktop.ModemManager1.Modem.Messaging", "Create"): ["org.andy.Telephony.SendSms"],
    ("org.freedesktop.ModemManager1.Sms", "Send"): ["org.andy.Telephony.SendSms"],
    ("org.freedesktop.ModemManager1.Modem", "Enable"): ["org.andy.Telephony.SetAirplaneMode"],
    ("org.freedesktop.NetworkManager", "WirelessEnabled"): ["org.andy.Network.SetWifiEnabled", "org.andy.Network.Monitor"],
    ("org.freedesktop.NetworkManager", "ActivateConnection"): ["org.andy.Network.Connect"],
    ("org.freedesktop.NetworkManager", "AddAndActivateConnection"): ["org.andy.Network.Connect"],
    ("org.freedesktop.NetworkManager", "DeactivateConnection"): ["org.andy.Network.Disconnect"],
    ("org.freedesktop.NetworkManager.Device", "Disconnect"): ["org.andy.Network.Disconnect"],
    ("org.freedesktop.NetworkManager.Device.Wireless", "RequestScan"): ["org.andy.Network.Scan"],
    ("org.freedesktop.NetworkManager.Settings.Connection", "Delete"): ["org.andy.Network.Forget"],
    ("org.freedesktop.Notifications", "Notify"): ["org.andy.Notifications.Post"],
    ("org.freedesktop.Notifications", "CloseNotification"): ["org.andy.Notifications.Dismiss"],
    ("org.freedesktop.Notifications", "ActionInvoked"): ["org.andy.Notifications.InvokeAction"],
    ("org.freedesktop.login1.Session", "SetBrightness"): ["org.andy.Display.SetBrightness"],
    ("org.bluez.Adapter1", "Powered"): ["org.andy.Bluetooth.SetPowered", "org.andy.Bluetooth.Monitor"],
    ("net.hadess.SensorProxy", "ClaimAccelerometer"): ["org.andy.Sensors.Claim"],
    ("net.hadess.SensorProxy", "ReleaseAccelerometer"): ["org.andy.Sensors.Release"],
    ("net.hadess.SensorProxy", "ClaimLight"): ["org.andy.Sensors.Claim"],
    ("net.hadess.SensorProxy", "ReleaseLight"): ["org.andy.Sensors.Release"],
    ("net.hadess.SensorProxy", "ClaimProximity"): ["org.andy.Sensors.Claim"],
    ("net.hadess.SensorProxy", "ReleaseProximity"): ["org.andy.Sensors.Release"],
}
NO_ANDROID_EQUIVALENT = {
    "org.freedesktop.ModemManager1.Modem": {"FactoryReset", "Command", "SetCurrentBands", "SetCurrentModes", "SetCurrentCapabilities",
                                            "SetPowerState", "Reset", "CreateBearer", "DeleteBearer", "ListBearers", "SetPrimarySimSlot",
                                            "GetCellInfo"},
    "org.freedesktop.ModemManager1.Sim": {"SendPin", "SendPuk", "EnablePin", "ChangePin", "SetPreferredNetworks"},
    "org.freedesktop.ModemManager1": {"ScanDevices", "SetLogging", "ReportKernelEvent", "InhibitDevice"},
}


def camel(fn: str) -> str:
    return "".join(p[:1].upper() + p[1:] for p in fn.split("_"))


def implemented_members(root: Path) -> dict[str, set[str]]:
    """Members andyd serves today: zbus interface blocks and their fns/properties/signals."""
    out: dict[str, set[str]] = {}
    for f in (root / "userland").rglob("*.rs"):
        text = f.read_text()
        for blk in re.finditer(r'#\[interface\(name = "([^"]+)"\)\]\s*impl[^{]*\{(.*?)\n\}', text, re.S):
            iface, body = blk.group(1), blk.group(2)
            names = set()
            for mm in re.finditer(r'(#\[zbus\(([^)]*)\)\]\s*)?pub\(crate\) async fn (\w+)', body):
                attr, fn = mm.group(2) or "", mm.group(3)
                explicit = re.search(r'name = "(\w+)"', attr)
                if explicit:
                    names.add(explicit.group(1))
                    continue
                if "property" in attr and fn.startswith("set_"):
                    fn = fn[4:]
                names.add(camel(fn))
            out.setdefault(iface, set()).update(names)
    return out
