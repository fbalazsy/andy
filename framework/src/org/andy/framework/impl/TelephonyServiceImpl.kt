// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.content.ContentValues
import android.content.Intent
import android.net.ConnectivityManager
import android.net.Uri
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import android.provider.Telephony
import android.telecom.TelecomManager
import android.telephony.AccessNetworkConstants
import android.telephony.CarrierConfigManager
import android.telephony.CellIdentity
import android.telephony.CellIdentityGsm
import android.telephony.CellIdentityLte
import android.telephony.CellIdentityNr
import android.telephony.CellIdentityTdscdma
import android.telephony.CellIdentityWcdma
import android.telephony.CellInfo
import android.telephony.CellSignalStrengthLte
import android.telephony.CellSignalStrengthNr
import android.telephony.NetworkScanRequest
import android.telephony.RadioAccessSpecifier
import android.telephony.SmsManager
import android.telephony.SubscriptionManager
import android.telephony.TelephonyManager
import android.telephony.TelephonyScanManager
import android.telephony.ims.ImsManager
import android.util.Log
import java.lang.reflect.InvocationTargetException
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.service.AndyInCallService
import org.andy.framework.service.activeSubscriptionId
import org.andy.framework.service.modemState
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.TelephonyIdl
import org.andy.framework.varlink.TelephonyService
import org.andy.framework.varlink.VarlinkError
import org.json.JSONObject

class TelephonyServiceImpl(private val svc: AndyFrameworkService) : TelephonyService {
    val hub = EventHub<TelephonyIdl.MonitorReply>()

    @Volatile
    private var mobileDataHold: Pair<Boolean, Long>? = null

    internal fun resolveMobileData(actual: Boolean): Boolean {
        val hold = mobileDataHold ?: return actual
        val now = android.os.SystemClock.elapsedRealtime()
        if (actual == hold.first || now >= hold.second) {
            mobileDataHold = null
            return actual
        }
        return hold.first
    }

    val hasSubscribers: Boolean
        get() = hub.hasSubscribers

    fun modemChanged() {
        hub.publish { TelephonyIdl.MonitorReply(TelephonyIdl.Event(modem = svc.modemState())) }
    }

    fun publishSms(sms: TelephonyIdl.Sms) {
        hub.publish(TelephonyIdl.MonitorReply(TelephonyIdl.Event(sms = sms)))
    }

    override fun getState(params: TelephonyIdl.GetStateParams, call: CallContext): TelephonyIdl.GetStateReply =
        TelephonyIdl.GetStateReply(state = svc.modemState())

    override fun setMobileData(params: TelephonyIdl.SetMobileDataParams, call: CallContext): TelephonyIdl.SetMobileDataReply {
        val tm = telephonyForSub(null) ?: throw VarlinkError.unavailable("telephony")
        mobileDataHold = params.enabled to (android.os.SystemClock.elapsedRealtime() + 2_000L)
        val ok = runCatching {
            tm.javaClass.getMethod(
                "setDataEnabledForReason",
                Int::class.javaPrimitiveType,
                Boolean::class.javaPrimitiveType,
            ).invoke(tm, 0 /* DATA_ENABLED_REASON_USER */, params.enabled)
            true
        }.getOrElse {
            runCatching {
                tm.javaClass.getMethod("setDataEnabled", Boolean::class.javaPrimitiveType)
                    .invoke(tm, params.enabled)
                true
            }.getOrDefault(false)
        }
        runCatching { Settings.Global.putInt(svc.contentResolver, "mobile_data", if (params.enabled) 1 else 0) }
        val subId = activeSubscriptionId()
        if (subId != SubscriptionManager.INVALID_SUBSCRIPTION_ID) {
            runCatching { Settings.Global.putInt(svc.contentResolver, "mobile_data$subId", if (params.enabled) 1 else 0) }
        }
        if (!ok) {
            mobileDataHold = null
            throw VarlinkError.unavailable("mobile_data")
        }
        if (!params.enabled) {
            svc.lastDataState = TelephonyManager.DATA_DISCONNECTED
        }
        svc.executor.execute { modemChanged() }
        return TelephonyIdl.SetMobileDataReply()
    }

    override fun setDataRoaming(params: TelephonyIdl.SetDataRoamingParams, call: CallContext): TelephonyIdl.SetDataRoamingReply {
        runCatching {
            Settings.Global.putInt(svc.contentResolver, Settings.Global.DATA_ROAMING, if (params.enabled) 1 else 0)
        }.onFailure { e ->
            throw VarlinkError.permissionDenied(e.message ?: "data_roaming write failed")
        }
        svc.executor.execute { modemChanged() }
        return TelephonyIdl.SetDataRoamingReply()
    }

    override fun setAirplaneMode(params: TelephonyIdl.SetAirplaneModeParams, call: CallContext): TelephonyIdl.SetAirplaneModeReply {
        val ok = runCatching {
            val cm = svc.getSystemService(ConnectivityManager::class.java) ?: return@runCatching false
            cm.javaClass.getMethod("setAirplaneMode", Boolean::class.javaPrimitiveType)
                .invoke(cm, params.enabled)
            true
        }.getOrElse {
            runCatching {
                Settings.Global.putInt(svc.contentResolver, Settings.Global.AIRPLANE_MODE_ON, if (params.enabled) 1 else 0)
                svc.sendBroadcast(Intent(Intent.ACTION_AIRPLANE_MODE_CHANGED).putExtra("state", params.enabled))
                true
            }.getOrDefault(false)
        }
        svc.executor.execute {
            modemChanged()
            svc.network.wifiChanged()
        }
        if (!ok) throw VarlinkError.unavailable("airplane_mode")
        return TelephonyIdl.SetAirplaneModeReply()
    }

    override fun dial(params: TelephonyIdl.DialParams, call: CallContext): TelephonyIdl.DialReply {
        val number = params.number.trim()
        if (number.isEmpty()) throw VarlinkError(TelephonyIdl.ERROR_INVALID_NUMBER)
        val uri = Uri.fromParts("tel", number, null)
        val placed = runCatching {
            val tm = svc.getSystemService(TelecomManager::class.java) ?: return@runCatching false
            tm.placeCall(uri, Bundle())
            true
        }.getOrElse { e ->
            Log.w(AndyFrameworkService.TAG, "TelecomManager.placeCall failed (${e.message}), falling back to ACTION_CALL")
            svc.launchActivity(Intent(Intent.ACTION_CALL, uri))
        }
        if (!placed) throw VarlinkError(TelephonyIdl.ERROR_NO_SERVICE)
        val pending = AndyInCallService.markPendingOutgoingDial(number)
        svc.executor.execute { modemChanged() }
        return TelephonyIdl.DialReply(call = pending)
    }

    override fun answer(params: TelephonyIdl.AnswerParams, call: CallContext): TelephonyIdl.AnswerReply {
        val answered = AndyInCallService.answerRinging() || runCatching {
            val tm = svc.getSystemService(TelecomManager::class.java) ?: return@runCatching false
            @Suppress("DEPRECATION")
            tm.acceptRingingCall()
            true
        }.getOrDefault(false)
        svc.executor.execute { modemChanged() }
        if (!answered) throw VarlinkError(TelephonyIdl.ERROR_NO_SUCH_CALL)
        return TelephonyIdl.AnswerReply()
    }

    override fun hangUp(params: TelephonyIdl.HangUpParams, call: CallContext): TelephonyIdl.HangUpReply {
        val endedInCall = AndyInCallService.hangupAll()
        if (!endedInCall) {
            runCatching {
                @Suppress("DEPRECATION")
                svc.getSystemService(TelecomManager::class.java)?.endCall()
            }
        }
        svc.executor.execute { modemChanged() }
        return TelephonyIdl.HangUpReply()
    }

    override fun setCallAudio(params: TelephonyIdl.SetCallAudioParams, call: CallContext): TelephonyIdl.SetCallAudioReply {
        params.muted?.let { AndyInCallService.setCallMuted(it) }
        params.speaker?.let { AndyInCallService.setSpeakerphone(it) }
        return TelephonyIdl.SetCallAudioReply()
    }

    override fun sendDtmf(params: TelephonyIdl.SendDtmfParams, call: CallContext): TelephonyIdl.SendDtmfReply {
        if (params.digits.isEmpty()) {
            throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "digits"))
        }
        if (!AndyInCallService.sendDtmf(params.digits)) {
            throw VarlinkError(TelephonyIdl.ERROR_NO_SUCH_CALL)
        }
        return TelephonyIdl.SendDtmfReply()
    }

    override fun sendSms(params: TelephonyIdl.SendSmsParams, call: CallContext): TelephonyIdl.SendSmsReply {
        val number = params.number.trim()
        if (number.isEmpty()) throw VarlinkError(TelephonyIdl.ERROR_INVALID_NUMBER)
        val baseMgr = svc.getSystemService(SmsManager::class.java)
            ?: throw VarlinkError.unavailable("sms")
        val subId = SubscriptionManager.getDefaultSmsSubscriptionId()
        val smsMgr = if (subId != SubscriptionManager.INVALID_SUBSCRIPTION_ID) {
            baseMgr.createForSubscriptionId(subId)
        } else {
            baseMgr
        }
        val parts = smsMgr.divideMessage(params.text)
        runCatching {
            if (parts.size > 1) {
                smsMgr.sendMultipartTextMessage(number, null, parts, null, null)
            } else {
                smsMgr.sendTextMessage(number, null, params.text, null, null)
            }
        }.onFailure {
            throw VarlinkError(TelephonyIdl.ERROR_NO_SERVICE)
        }
        val nowMs = System.currentTimeMillis()
        val insertedId = runCatching {
            val cv = ContentValues().apply {
                put(Telephony.Sms.ADDRESS, number)
                put(Telephony.Sms.BODY, params.text)
                put(Telephony.Sms.DATE, nowMs)
                put(Telephony.Sms.READ, 1)
                put(Telephony.Sms.SEEN, 1)
                put(Telephony.Sms.TYPE, Telephony.Sms.MESSAGE_TYPE_SENT)
            }
            svc.contentResolver.insert(Telephony.Sms.Sent.CONTENT_URI, cv)?.lastPathSegment?.toLongOrNull() ?: 0L
        }.getOrDefault(0L)
        return TelephonyIdl.SendSmsReply(
            sms = TelephonyIdl.Sms(
                id = insertedId,
                number = number,
                text = params.text,
                timestampUsec = nowMs * 1000L,
                incoming = false,
            ),
        )
    }

    override fun listSms(params: TelephonyIdl.ListSmsParams, call: CallContext): TelephonyIdl.ListSmsReply {
        val limit = (params.limit ?: 30L).coerceIn(1L, 200L).toInt()
        val out = ArrayList<TelephonyIdl.Sms>()
        runCatching {
            svc.contentResolver.query(
                Telephony.Sms.CONTENT_URI,
                arrayOf(
                    Telephony.Sms._ID,
                    Telephony.Sms.ADDRESS,
                    Telephony.Sms.BODY,
                    Telephony.Sms.DATE,
                    Telephony.Sms.TYPE,
                ),
                null,
                null,
                "${Telephony.Sms.DATE} DESC",
            )?.use { cur ->
                while (cur.moveToNext() && out.size < limit) {
                    out.add(
                        TelephonyIdl.Sms(
                            id = cur.getLong(0),
                            number = cur.getString(1) ?: "",
                            text = cur.getString(2) ?: "",
                            timestampUsec = cur.getLong(3) * 1000L,
                            incoming = cur.getInt(4) == Telephony.Sms.MESSAGE_TYPE_INBOX,
                        ),
                    )
                }
            }
        }
        return TelephonyIdl.ListSmsReply(messages = out)
    }

    override fun monitor(
        params: TelephonyIdl.MonitorParams,
        call: CallContext,
        emit: (TelephonyIdl.MonitorReply) -> Boolean,
    ) {
        hub.stream(
            initial = { TelephonyIdl.MonitorReply(TelephonyIdl.Event(modem = svc.modemState())) },
            emit = emit,
            onSubscribed = { svc.flushPendingSms() },
        )
    }

    @Suppress("OVERRIDE_DEPRECATION")
    override fun getSmsDiagnostics(
        params: TelephonyIdl.GetSmsDiagnosticsParams,
        call: CallContext,
    ): TelephonyIdl.GetSmsDiagnosticsReply = TelephonyIdl.GetSmsDiagnosticsReply()

    override fun listSims(params: TelephonyIdl.ListSimsParams, call: CallContext): TelephonyIdl.ListSimsReply {
        val sm = svc.getSystemService(SubscriptionManager::class.java)
        val tm = svc.getSystemService(TelephonyManager::class.java)
        val emergencyNumbers = runCatching {
            tm?.emergencyNumberList?.values?.flatten()?.mapNotNull { it.number }?.distinct()?.sorted() ?: emptyList()
        }.getOrDefault(emptyList())
        val activeInfos = runCatching { sm?.activeSubscriptionInfoList.orEmpty() }.getOrDefault(emptyList())
        val sims = activeInfos.map { info ->
            val slotState = runCatching { tm?.getSimState(info.simSlotIndex) }.getOrNull() ?: TelephonyManager.SIM_STATE_UNKNOWN
            TelephonyIdl.SimSlot(
                slotIndex = info.simSlotIndex.toLong(),
                subId = info.subscriptionId.toLong(),
                active = true,
                simState = simStateName(slotState),
                esim = info.isEmbedded,
                operatorName = info.carrierName?.toString()?.takeIf { it.isNotBlank() }
                    ?: info.displayName?.toString().orEmpty(),
                iccid = info.iccId?.takeIf { it.isNotBlank() },
                emergencyNumbers = emergencyNumbers,
            )
        }
        return TelephonyIdl.ListSimsReply(
            sims = sims,
            defaultVoiceSubId = SubscriptionManager.getDefaultVoiceSubscriptionId().toLong(),
            defaultSmsSubId = SubscriptionManager.getDefaultSmsSubscriptionId().toLong(),
            defaultDataSubId = SubscriptionManager.getDefaultDataSubscriptionId().toLong(),
        )
    }

    override fun getImsState(params: TelephonyIdl.GetImsStateParams, call: CallContext): TelephonyIdl.GetImsStateReply {
        val subId = params.subId?.toInt() ?: activeSubscriptionId()
        val tm = telephonyForSub(params.subId)
        val imsMgr = runCatching { svc.getSystemService(ImsManager::class.java) }.getOrNull()
        val mmTel = if (subId != SubscriptionManager.INVALID_SUBSCRIPTION_ID) {
            runCatching { imsMgr?.getImsMmTelManager(subId) }.getOrNull()
        } else null
        val volte = runCatching { mmTel?.isAdvancedCallingSettingEnabled == true }.getOrDefault(false)
        val vowifi = runCatching { mmTel?.isVoWiFiSettingEnabled == true }.getOrDefault(false)
        val vonr = runCatching {
            tm?.javaClass?.getMethod("isVoNrEnabled")?.invoke(tm) as? Boolean ?: false
        }.getOrDefault(false)
        val registered = runCatching {
            tm?.javaClass?.getMethod("isImsRegistered")?.invoke(tm) as? Boolean ?: false
        }.getOrDefault(false)
        val smsOverIms = runCatching {
            val ccm = svc.getSystemService(CarrierConfigManager::class.java) ?: return@runCatching false
            if (subId == SubscriptionManager.INVALID_SUBSCRIPTION_ID) return@runCatching false
            ccm.getConfigForSubId(subId)?.getBoolean("imssms.sms_over_ims_supported_bool", false) == true
        }.getOrDefault(false)
        return TelephonyIdl.GetImsStateReply(
            ims = TelephonyIdl.ImsState(
                registered = registered,
                volteEnabled = volte,
                vowifiEnabled = vowifi,
                vonrEnabled = vonr,
                smsOverIms = smsOverIms,
            ),
        )
    }

    override fun holdCall(params: TelephonyIdl.HoldCallParams, call: CallContext): TelephonyIdl.HoldCallReply {
        if (!AndyInCallService.holdCall(params.id, params.held)) {
            throw VarlinkError(TelephonyIdl.ERROR_NO_SUCH_CALL)
        }
        svc.executor.execute { modemChanged() }
        return TelephonyIdl.HoldCallReply()
    }

    override fun mergeCalls(params: TelephonyIdl.MergeCallsParams, call: CallContext): TelephonyIdl.MergeCallsReply {
        if (!AndyInCallService.mergeCalls(params.id)) {
            throw VarlinkError(TelephonyIdl.ERROR_NO_SUCH_CALL)
        }
        svc.executor.execute { modemChanged() }
        return TelephonyIdl.MergeCallsReply()
    }

    override fun getSignalMetrics(
        params: TelephonyIdl.GetSignalMetricsParams,
        call: CallContext,
    ): TelephonyIdl.GetSignalMetricsReply {
        val tm = telephonyForSub(params.subId) ?: throw VarlinkError(TelephonyIdl.ERROR_NO_SERVICE)
        val ss = runCatching { tm.signalStrength }.getOrNull() ?: throw VarlinkError(TelephonyIdl.ERROR_NO_SERVICE)
        val strengths = ss.cellSignalStrengths
        val nr = strengths.filterIsInstance<CellSignalStrengthNr>().firstOrNull()
        val lte = strengths.filterIsInstance<CellSignalStrengthLte>().firstOrNull()
        val metrics = when {
            nr != null -> TelephonyIdl.SignalMetrics(
                dbm = nr.dbm.toLong(),
                rsrp = nr.ssRsrp.validMetric(),
                rsrq = nr.ssRsrq.validMetric(),
                snr = nr.ssSinr.validMetric(),
            )
            lte != null -> TelephonyIdl.SignalMetrics(
                dbm = lte.dbm.toLong(),
                rsrp = lte.rsrp.validMetric(),
                rsrq = lte.rsrq.validMetric(),
                snr = lte.rssnr.validMetric(),
            )
            strengths.isNotEmpty() -> TelephonyIdl.SignalMetrics(
                dbm = strengths.first().dbm.toLong(),
                rsrp = null,
                rsrq = null,
                snr = null,
            )
            else -> throw VarlinkError(TelephonyIdl.ERROR_NO_SERVICE)
        }
        return TelephonyIdl.GetSignalMetricsReply(signal = metrics)
    }

    override fun setDefaultSub(
        params: TelephonyIdl.SetDefaultSubParams,
        call: CallContext,
    ): TelephonyIdl.SetDefaultSubReply {
        val subId = params.subId.toInt()
        if (subId < 0) {
            throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "subId"))
        }
        val sm = svc.getSystemService(SubscriptionManager::class.java)
            ?: throw VarlinkError.unavailable("telephony")
        val methodNames = when (params.kind) {
            TelephonyIdl.SetDefaultSubParamsKind.VOICE ->
                listOf("setDefaultVoiceSubId", "setDefaultVoiceSubscriptionId")
            TelephonyIdl.SetDefaultSubParamsKind.SMS ->
                listOf("setDefaultSmsSubId", "setDefaultSmsSubscriptionId")
            TelephonyIdl.SetDefaultSubParamsKind.DATA ->
                listOf("setDefaultDataSubId", "setDefaultDataSubscriptionId")
        }
        var invoked = false
        for (name in methodNames) {
            try {
                sm.javaClass.getMethod(name, Int::class.javaPrimitiveType).invoke(sm, subId)
                invoked = true
                break
            } catch (e: InvocationTargetException) {
                val cause = e.targetException
                if (cause is SecurityException) {
                    throw VarlinkError.permissionDenied(cause.message ?: name)
                }
            } catch (_: NoSuchMethodException) {
                continue
            } catch (e: SecurityException) {
                throw VarlinkError.permissionDenied(e.message ?: name)
            }
        }
        if (!invoked) throw VarlinkError.unavailable("telephony")
        svc.executor.execute { modemChanged() }
        return TelephonyIdl.SetDefaultSubReply()
    }

    override fun unlockSimPin(
        params: TelephonyIdl.UnlockSimPinParams,
        call: CallContext,
    ): TelephonyIdl.UnlockSimPinReply {
        val slotIndex = params.slotIndex.toInt()
        val pin = params.pin.trim()
        if (slotIndex < 0) {
            throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "slotIndex"))
        }
        if (pin.isEmpty()) {
            throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "pin"))
        }
        val baseTm = svc.getSystemService(TelephonyManager::class.java)
            ?: throw VarlinkError.unavailable("telephony")
        val sm = svc.getSystemService(SubscriptionManager::class.java)
        val subId = runCatching {
            sm?.getActiveSubscriptionInfoForSimSlotIndex(slotIndex)?.subscriptionId
                ?: sm?.getSubscriptionIds(slotIndex)?.firstOrNull()
        }.getOrNull() ?: SubscriptionManager.INVALID_SUBSCRIPTION_ID
        val tm = if (subId != SubscriptionManager.INVALID_SUBSCRIPTION_ID) {
            baseTm.createForSubscriptionId(subId)
        } else {
            baseTm
        }

        val retries = try {
            val pinResult = tm.javaClass.getMethod("supplyIccLockPin", String::class.java).invoke(tm, pin)
                ?: throw VarlinkError.unavailable("sim_pin")
            val result = pinResult.javaClass.getMethod("getResult").invoke(pinResult) as Int
            val attempts = pinResult.javaClass.getMethod("getAttemptsRemaining").invoke(pinResult) as Int
            // PinResult: 0 = SUCCESS, 1 = INCORRECT, 2 = FAILURE, 3 = ABORTED
            if (result != 0 && result != 1 && attempts < 0) {
                throw VarlinkError.unavailable("sim_pin")
            }
            attempts.coerceAtLeast(0).toLong()
        } catch (e: VarlinkError) {
            throw e
        } catch (e: InvocationTargetException) {
            val cause = e.targetException
            if (cause is SecurityException) {
                throw VarlinkError.permissionDenied(cause.message ?: "supplyIccLockPin")
            }
            supplyPinFallback(tm, subId, pin)
        } catch (e: SecurityException) {
            throw VarlinkError.permissionDenied(e.message ?: "supplyIccLockPin")
        } catch (_: Exception) {
            supplyPinFallback(tm, subId, pin)
        }

        svc.executor.execute { modemChanged() }
        return TelephonyIdl.UnlockSimPinReply(remainingRetries = retries)
    }

    override fun setPreferredNetworkMode(
        params: TelephonyIdl.SetPreferredNetworkModeParams,
        call: CallContext,
    ): TelephonyIdl.SetPreferredNetworkModeReply {
        val gsm = TelephonyManager.NETWORK_TYPE_BITMASK_GSM or
            TelephonyManager.NETWORK_TYPE_BITMASK_GPRS or
            TelephonyManager.NETWORK_TYPE_BITMASK_EDGE
        val wcdma = TelephonyManager.NETWORK_TYPE_BITMASK_UMTS or
            TelephonyManager.NETWORK_TYPE_BITMASK_HSDPA or
            TelephonyManager.NETWORK_TYPE_BITMASK_HSUPA or
            TelephonyManager.NETWORK_TYPE_BITMASK_HSPA or
            TelephonyManager.NETWORK_TYPE_BITMASK_HSPAP
        val lte = TelephonyManager.NETWORK_TYPE_BITMASK_LTE
        val nr = TelephonyManager.NETWORK_TYPE_BITMASK_NR

        val bitmask = when (params.mode.trim().lowercase()) {
            "nr_lte", "5g" -> nr or lte or wcdma or gsm
            "nr_only", "nr" -> nr
            "lte", "4g" -> lte or wcdma or gsm
            "lte_only" -> lte
            "wcdma", "3g" -> wcdma or gsm
            "wcdma_only" -> wcdma
            "gsm", "2g" -> gsm
            else -> throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "mode"))
        }
        val tm = telephonyForSub(params.subId) ?: throw VarlinkError(TelephonyIdl.ERROR_NO_SERVICE)
        try {
            tm.javaClass.getMethod(
                "setAllowedNetworkTypesForReason",
                Int::class.javaPrimitiveType,
                Long::class.javaPrimitiveType,
            ).invoke(tm, 0 /* ALLOWED_NETWORK_TYPES_REASON_USER */, bitmask)
        } catch (e: InvocationTargetException) {
            val cause = e.targetException
            if (cause is SecurityException) {
                throw VarlinkError.permissionDenied(cause.message ?: "setAllowedNetworkTypesForReason")
            }
            throw VarlinkError.unavailable("preferred_network_mode")
        } catch (e: SecurityException) {
            throw VarlinkError.permissionDenied(e.message ?: "setAllowedNetworkTypesForReason")
        } catch (_: Exception) {
            throw VarlinkError.unavailable("preferred_network_mode")
        }
        svc.executor.execute { modemChanged() }
        return TelephonyIdl.SetPreferredNetworkModeReply()
    }

    override fun scanNetworks(
        params: TelephonyIdl.ScanNetworksParams,
        call: CallContext,
    ): TelephonyIdl.ScanNetworksReply {
        val tm = telephonyForSub(params.subId) ?: throw VarlinkError(TelephonyIdl.ERROR_NO_SERVICE)
        val specifiers = arrayOf(
            RadioAccessSpecifier(AccessNetworkConstants.AccessNetworkType.NGRAN, null, null),
            RadioAccessSpecifier(AccessNetworkConstants.AccessNetworkType.EUTRAN, null, null),
            RadioAccessSpecifier(AccessNetworkConstants.AccessNetworkType.UTRAN, null, null),
            RadioAccessSpecifier(AccessNetworkConstants.AccessNetworkType.GERAN, null, null),
        )
        val request = NetworkScanRequest(
            NetworkScanRequest.SCAN_TYPE_ONE_SHOT,
            specifiers,
            60,
            60,
            false,
            1,
            null,
        )
        val latch = CountDownLatch(1)
        val results = CopyOnWriteArrayList<CellInfo>()
        val scanError = AtomicInteger(0)
        val callback = object : TelephonyScanManager.NetworkScanCallback() {
            override fun onResults(cellInfos: MutableList<CellInfo>) {
                results.addAll(cellInfos)
            }

            override fun onComplete() {
                latch.countDown()
            }

            override fun onError(error: Int) {
                scanError.set(error)
                latch.countDown()
            }
        }
        val scan = try {
            tm.requestNetworkScan(request, svc.executor, callback)
        } catch (e: SecurityException) {
            throw VarlinkError.permissionDenied(e.message ?: "requestNetworkScan")
        } catch (_: Exception) {
            null
        } ?: throw VarlinkError(TelephonyIdl.ERROR_NO_SERVICE)

        try {
            latch.await(45L, TimeUnit.SECONDS)
        } finally {
            runCatching { scan.stopScan() }
        }
        if (results.isEmpty() && scanError.get() != 0) {
            throw VarlinkError(TelephonyIdl.ERROR_NO_SERVICE)
        }

        val byCode = LinkedHashMap<String, TelephonyIdl.NetworkOperator>()
        for (cell in results) {
            val identity = cell.cellIdentity
            val (mcc, mnc) = extractMccMnc(identity)
            val code = if (!mcc.isNullOrBlank() && !mnc.isNullOrBlank()) "$mcc$mnc" else continue
            val name = identity.operatorAlphaLong?.toString()?.takeIf { it.isNotBlank() }
                ?: identity.operatorAlphaShort?.toString()?.takeIf { it.isNotBlank() }
                ?: code
            val existing = byCode[code]
            if (existing == null) {
                byCode[code] = TelephonyIdl.NetworkOperator(
                    operatorCode = code,
                    operatorName = name,
                    available = true,
                    current = cell.isRegistered,
                )
            } else {
                byCode[code] = existing.copy(
                    operatorName = if (existing.operatorName == existing.operatorCode && name != code) name else existing.operatorName,
                    current = existing.current || cell.isRegistered,
                )
            }
        }
        return TelephonyIdl.ScanNetworksReply(operators = byCode.values.toList())
    }

    override fun sendUssd(
        params: TelephonyIdl.SendUssdParams,
        call: CallContext,
    ): TelephonyIdl.SendUssdReply {
        val code = params.code.trim()
        if (code.isEmpty()) {
            throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "code"))
        }
        val tm = telephonyForSub(params.subId) ?: throw VarlinkError(TelephonyIdl.ERROR_NO_SERVICE)
        val latch = CountDownLatch(1)
        val responseRef = AtomicReference<String?>(null)
        val callback = object : TelephonyManager.UssdResponseCallback() {
            override fun onReceiveUssdResponse(
                telephonyManager: TelephonyManager,
                request: String,
                response: CharSequence,
            ) {
                responseRef.set(response.toString())
                latch.countDown()
            }

            override fun onReceiveUssdResponseFailed(
                telephonyManager: TelephonyManager,
                request: String,
                failureCode: Int,
            ) {
                latch.countDown()
            }
        }
        try {
            tm.sendUssdRequest(code, callback, Handler(Looper.getMainLooper()))
        } catch (e: SecurityException) {
            throw VarlinkError.permissionDenied(e.message ?: "sendUssd")
        } catch (_: Exception) {
            throw VarlinkError(TelephonyIdl.ERROR_NO_SERVICE)
        }
        if (!latch.await(30L, TimeUnit.SECONDS)) {
            throw VarlinkError.unavailable("ussd_timeout")
        }
        val text = responseRef.get() ?: throw VarlinkError(TelephonyIdl.ERROR_NO_SERVICE)
        return TelephonyIdl.SendUssdReply(response = text)
    }

    override fun listApns(
        params: TelephonyIdl.ListApnsParams,
        call: CallContext,
    ): TelephonyIdl.ListApnsReply {
        val subId = params.subId?.toInt() ?: activeSubscriptionId()
        val tm = telephonyForSub(params.subId)
        val numeric = runCatching { tm?.simOperator }.getOrNull().orEmpty()
        val preferApnId = runCatching {
            val preferUri = if (subId != SubscriptionManager.INVALID_SUBSCRIPTION_ID) {
                Uri.withAppendedPath(Telephony.Carriers.CONTENT_URI, "preferapn/subId/$subId")
            } else {
                Uri.withAppendedPath(Telephony.Carriers.CONTENT_URI, "preferapn")
            }
            svc.contentResolver.query(
                preferUri,
                arrayOf(Telephony.Carriers._ID),
                null,
                null,
                null,
            )?.use { cur ->
                if (cur.moveToFirst()) cur.getLong(0) else null
            }
        }.getOrNull()

        val out = ArrayList<TelephonyIdl.Apn>()
        val selection = if (numeric.isNotEmpty()) "${Telephony.Carriers.NUMERIC} = ?" else null
        val selectionArgs = if (numeric.isNotEmpty()) arrayOf(numeric) else null
        try {
            svc.contentResolver.query(
                Telephony.Carriers.CONTENT_URI,
                arrayOf(
                    Telephony.Carriers._ID,
                    Telephony.Carriers.NAME,
                    Telephony.Carriers.APN,
                    Telephony.Carriers.PROTOCOL,
                    Telephony.Carriers.CURRENT,
                ),
                selection,
                selectionArgs,
                null,
            )?.use { cur ->
                while (cur.moveToNext()) {
                    val id = cur.getLong(0)
                    out.add(
                        TelephonyIdl.Apn(
                            id = id,
                            name = cur.getString(1) ?: "",
                            apn = cur.getString(2) ?: "",
                            protocol = cur.getString(3)?.takeIf { it.isNotBlank() } ?: "IP",
                            active = if (preferApnId != null) id == preferApnId else cur.getInt(4) == 1,
                        ),
                    )
                }
            }
        } catch (e: SecurityException) {
            throw VarlinkError.permissionDenied(e.message ?: "listApns")
        }
        return TelephonyIdl.ListApnsReply(apns = out)
    }

    override fun deleteSms(params: TelephonyIdl.DeleteSmsParams, call: CallContext): TelephonyIdl.DeleteSmsReply {
        runCatching {
            svc.contentResolver.delete(
                Telephony.Sms.CONTENT_URI,
                "${Telephony.Sms._ID} = ?",
                arrayOf(params.id.toString()),
            )
        }.onFailure { e ->
            throw VarlinkError.permissionDenied(e.message ?: "deleteSms failed")
        }
        return TelephonyIdl.DeleteSmsReply()
    }

    private fun supplyPinFallback(tm: TelephonyManager, subId: Int, pin: String): Long {
        val arr = runCatching {
            tm.javaClass.getMethod("supplyPinReportResult", String::class.java).invoke(tm, pin) as? IntArray
        }.getOrNull() ?: runCatching {
            val getITelephony = tm.javaClass.getDeclaredMethod("getITelephony").apply { isAccessible = true }
            val iTelephony = getITelephony.invoke(tm) ?: return@runCatching null
            iTelephony.javaClass.getMethod(
                "supplyPinReportResultForSubscriber",
                Int::class.javaPrimitiveType,
                String::class.java,
            ).invoke(iTelephony, subId, pin) as? IntArray
        }.getOrNull() ?: throw VarlinkError.unavailable("sim_pin")
        if (arr.size < 2) throw VarlinkError.unavailable("sim_pin")
        return arr[1].coerceAtLeast(0).toLong()
    }

    private fun extractMccMnc(identity: CellIdentity): Pair<String?, String?> = when (identity) {
        is CellIdentityNr -> identity.mccString to identity.mncString
        is CellIdentityLte -> identity.mccString to identity.mncString
        is CellIdentityWcdma -> identity.mccString to identity.mncString
        is CellIdentityGsm -> identity.mccString to identity.mncString
        is CellIdentityTdscdma -> identity.mccString to identity.mncString
        else -> null to null
    }

    private fun telephonyForSub(subId: Long?): TelephonyManager? {
        val base = runCatching { svc.getSystemService(TelephonyManager::class.java) }.getOrNull() ?: return null
        val targetSub = subId?.toInt() ?: activeSubscriptionId()
        return if (targetSub != SubscriptionManager.INVALID_SUBSCRIPTION_ID) {
            base.createForSubscriptionId(targetSub)
        } else {
            base
        }
    }

    private fun Int.validMetric(): Long? =
        if (this == CellInfo.UNAVAILABLE || this == Int.MAX_VALUE || this == Int.MIN_VALUE) null else this.toLong()

    private fun simStateName(state: Int): String = when (state) {
        TelephonyManager.SIM_STATE_ABSENT -> "absent"
        TelephonyManager.SIM_STATE_PIN_REQUIRED -> "pin_required"
        TelephonyManager.SIM_STATE_PUK_REQUIRED -> "puk_required"
        TelephonyManager.SIM_STATE_NETWORK_LOCKED -> "network_locked"
        TelephonyManager.SIM_STATE_READY -> "ready"
        TelephonyManager.SIM_STATE_NOT_READY -> "not_ready"
        TelephonyManager.SIM_STATE_PERM_DISABLED -> "perm_disabled"
        TelephonyManager.SIM_STATE_CARD_IO_ERROR -> "card_io_error"
        TelephonyManager.SIM_STATE_CARD_RESTRICTED -> "card_restricted"
        else -> "unknown"
    }
}
