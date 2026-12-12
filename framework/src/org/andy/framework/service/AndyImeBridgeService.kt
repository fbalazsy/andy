package org.andy.framework.service

import android.inputmethodservice.InputMethodService
import android.os.SystemClock
import android.text.InputType
import android.util.Log
import android.view.InputDevice
import android.view.KeyCharacterMap
import android.view.KeyEvent
import android.view.View
import android.view.inputmethod.EditorInfo
import java.util.concurrent.atomic.AtomicReference

/**
 * Input method without UI for Android apps shown in session windows.
 *
 * It never draws a soft keyboard (`onEvaluateInputViewShown() = false`,
 * `onCreateInputView() = null`). Instead it:
 * 1. tells [VirtualWindowManager] when an editable field gains or loses focus, with its
 *    `inputType`, so the session's on-screen keyboard opens with a matching layout;
 * 2. commits text, deletions, editor actions and clipboard context actions from the session
 *    through the [android.view.inputmethod.InputConnection], independent of display 0 focus.
 */
class AndyImeBridgeService : InputMethodService() {
    companion object {
        private const val TAG = "AndyImeBridge"
        private val activeService = AtomicReference<AndyImeBridgeService?>(null)

        private fun isInputTargetMatching(ei: EditorInfo?, pkg: String): Boolean {
            val eiPkg = ei?.packageName
            if (eiPkg.isNullOrEmpty() || eiPkg == pkg) return true
            // Allow cross-package activities hosted inside `pkg`'s VirtualDisplay
            // (e.g. microG/GMS sign-in, Chrome Custom Tabs, OAuth, banking 2FA, WebView dialogs).
            if (!VirtualWindowManager.hasActiveSession(eiPkg)) {
                if (VirtualWindowManager.lastFocusedPackage == pkg ||
                    VirtualWindowManager.listActiveWindows().size == 1
                ) {
                    return true
                }
            }
            return false
        }

        fun commitUtf8(pkg: String, text: String): Boolean {
            if (text.isEmpty()) return true
            val svc = activeService.get() ?: return false
            val ic = svc.currentInputConnection ?: return false
            val ei = svc.currentInputEditorInfo
            if (!isInputTargetMatching(ei, pkg)) {
                return false
            }
            return runCatching {
                if (text == "\n" || text == "\r") {
                    return performEnterInternal(svc, ic, ei)
                }
                ic.commitText(text, 1)
            }.getOrDefault(false)
        }

        fun deleteBackward(pkg: String, count: Int): Boolean {
            val svc = activeService.get() ?: return false
            val ic = svc.currentInputConnection ?: return false
            val ei = svc.currentInputEditorInfo
            if (!isInputTargetMatching(ei, pkg)) {
                return false
            }
            val n = count.coerceIn(1, 64)
            return runCatching {
                val sel = ic.getSelectedText(0)
                if (!sel.isNullOrEmpty()) {
                    ic.commitText("", 1)
                } else if (n == 1) {
                    // Use KEYCODE_DEL for single-character Backspace (matches Gboard behavior and
                    // works reliably in Chrome Incognito Omnibox / WebViews where deleteSurroundingText
                    // can silently no-op under IME_FLAG_NO_PERSONALIZED_LEARNING).
                    sendKeyDownUp(pkg, KeyEvent.KEYCODE_DEL)
                } else {
                    ic.deleteSurroundingText(n, 0)
                }
            }.getOrDefault(false)
        }

        fun performEnter(pkg: String): Boolean {
            val svc = activeService.get() ?: return false
            val ic = svc.currentInputConnection ?: return false
            val ei = svc.currentInputEditorInfo
            if (!isInputTargetMatching(ei, pkg)) {
                return false
            }
            return runCatching {
                performEnterInternal(svc, ic, ei)
            }.getOrDefault(false)
        }

        fun performContextAction(pkg: String, actionId: Int): Boolean {
            val svc = activeService.get() ?: return false
            val ic = svc.currentInputConnection ?: return false
            val ei = svc.currentInputEditorInfo
            if (!isInputTargetMatching(ei, pkg)) {
                return false
            }
            return runCatching { ic.performContextMenuAction(actionId) }.getOrDefault(false)
        }

        fun sendKeyDownUp(pkg: String, keyCode: Int, metaState: Int = 0): Boolean {
            val svc = activeService.get() ?: return false
            val ic = svc.currentInputConnection ?: return false
            val ei = svc.currentInputEditorInfo
            if (!isInputTargetMatching(ei, pkg)) {
                return false
            }
            return runCatching {
                val now = SystemClock.uptimeMillis()
                val down = KeyEvent(
                    now,
                    now,
                    KeyEvent.ACTION_DOWN,
                    keyCode,
                    0,
                    metaState,
                    KeyCharacterMap.VIRTUAL_KEYBOARD,
                    0,
                    KeyEvent.FLAG_SOFT_KEYBOARD or KeyEvent.FLAG_KEEP_TOUCH_MODE,
                    InputDevice.SOURCE_KEYBOARD,
                )
                val up = KeyEvent(
                    now,
                    now + 8L,
                    KeyEvent.ACTION_UP,
                    keyCode,
                    0,
                    metaState,
                    KeyCharacterMap.VIRTUAL_KEYBOARD,
                    0,
                    KeyEvent.FLAG_SOFT_KEYBOARD or KeyEvent.FLAG_KEEP_TOUCH_MODE,
                    InputDevice.SOURCE_KEYBOARD,
                )
                ic.sendKeyEvent(down) && ic.sendKeyEvent(up)
            }.getOrDefault(false)
        }

        private fun performEnterInternal(
            svc: AndyImeBridgeService,
            ic: android.view.inputmethod.InputConnection,
            ei: EditorInfo?,
        ): Boolean {
            val inputType = ei?.inputType ?: 0
            val imeOptions = ei?.imeOptions ?: 0
            val isMultiLine = (inputType and InputType.TYPE_TEXT_FLAG_MULTI_LINE) != 0
            val noEnterAction = (imeOptions and EditorInfo.IME_FLAG_NO_ENTER_ACTION) != 0
            val action = imeOptions and EditorInfo.IME_MASK_ACTION
            if (!isMultiLine && !noEnterAction &&
                action != EditorInfo.IME_ACTION_NONE &&
                action != EditorInfo.IME_ACTION_UNSPECIFIED
            ) {
                if (ic.performEditorAction(action)) {
                    return true
                }
            }
            val now = SystemClock.uptimeMillis()
            val down = KeyEvent(
                now,
                now,
                KeyEvent.ACTION_DOWN,
                KeyEvent.KEYCODE_ENTER,
                0,
                0,
                KeyCharacterMap.VIRTUAL_KEYBOARD,
                0,
                KeyEvent.FLAG_SOFT_KEYBOARD or KeyEvent.FLAG_KEEP_TOUCH_MODE,
                InputDevice.SOURCE_KEYBOARD,
            )
            val up = KeyEvent(
                now,
                now + 8L,
                KeyEvent.ACTION_UP,
                KeyEvent.KEYCODE_ENTER,
                0,
                0,
                KeyCharacterMap.VIRTUAL_KEYBOARD,
                0,
                KeyEvent.FLAG_SOFT_KEYBOARD or KeyEvent.FLAG_KEEP_TOUCH_MODE,
                InputDevice.SOURCE_KEYBOARD,
            )
            return ic.sendKeyEvent(down) && ic.sendKeyEvent(up)
        }
    }

    @Volatile
    private var lastEditablePkg: String? = null

    @Volatile
    private var suppressHideUntilMs: Long = 0L

    override fun onCreate() {
        super.onCreate()
        activeService.set(this)
        Log.i(TAG, "AndyImeBridgeService created (headless Wayland text-input-v3 bridge)")
    }

    override fun onDestroy() {
        activeService.compareAndSet(this, null)
        // Do NOT dismiss Linux OSK on onDestroy: Android may momentarily rebind IME when Display 0
        // (SurfaceHostActivity) receives a hardware touch on the Linux OSK itself.
        super.onDestroy()
    }

    override fun onEvaluateFullscreenMode(): Boolean = false

    override fun onEvaluateInputViewShown(): Boolean = false

    override fun onCreateInputView(): View? = null

    override fun onStartInput(attribute: EditorInfo?, restarting: Boolean) {
        super.onStartInput(attribute, restarting)
        activeService.set(this)
        val pkg = attribute?.packageName ?: return
        // Never let Display 0's Wayland host Activity steal or dismiss an embedded app's Linux OSK.
        if (pkg == "org.andy.surface" || pkg == packageName) {
            return
        }
        val inputType = attribute.inputType
        val prevPkg = lastEditablePkg
        if (inputType != InputType.TYPE_NULL) {
            if (prevPkg != null && prevPkg != pkg) {
                VirtualWindowManager.notifyImeState(prevPkg, false, 0)
            }
            lastEditablePkg = pkg
            if (!restarting) {
                suppressHideUntilMs = SystemClock.uptimeMillis() + 600L
                Log.i(TAG, "onStartInput pkg=$pkg inputType=0x${inputType.toString(16)} -> Linux OSK")
                VirtualWindowManager.notifyImeState(pkg, true, inputType)
            }
        } else if (pkg == prevPkg && SystemClock.uptimeMillis() >= suppressHideUntilMs) {
            // Same embedded app explicitly moved focus to a non-editable view
            // (ignoring transient TYPE_NULL fired during VirtualDisplay OSK resize relayout).
            lastEditablePkg = null
            VirtualWindowManager.notifyImeState(pkg, false, 0)
        }
    }

    override fun onShowInputRequested(flags: Int, configChange: Boolean): Boolean {
        val ei = currentInputEditorInfo
        val pkg = ei?.packageName
        if (pkg == null || pkg == "org.andy.surface" || pkg == packageName) {
            return false
        }
        // On Android 16 VirtualDisplays, an app may call showSoftInput() before IMMS delivers
        // an updated EditorInfo (leaving inputType == TYPE_NULL). Always honour explicit show
        // requests by falling back to TYPE_CLASS_TEXT, and suppress transient TYPE_NULL hides
        // caused by the resulting VirtualDisplay OSK resize relayout.
        val rawType = ei.inputType
        val effectiveType = if (rawType != InputType.TYPE_NULL) rawType else InputType.TYPE_CLASS_TEXT
        lastEditablePkg = pkg
        suppressHideUntilMs = SystemClock.uptimeMillis() + 600L
        Log.i(TAG, "onShowInputRequested pkg=$pkg rawType=0x${rawType.toString(16)} eff=0x${effectiveType.toString(16)} -> Linux OSK")
        VirtualWindowManager.notifyImeState(pkg, true, effectiveType)
        // Strictly return false so Android never creates or draws an Android IME window.
        return false
    }

    override fun onFinishInput() {
        // Only clear Linux OSK on explicit hideWindow() or same-package TYPE_NULL transition;
        // transient onFinishInput() fires when Display 0 touches the Linux OSK itself.
        super.onFinishInput()
    }

    override fun hideWindow() {
        val pkg = currentInputEditorInfo?.packageName
        if (pkg != null && pkg == lastEditablePkg) {
            lastEditablePkg = null
            VirtualWindowManager.notifyImeState(pkg, false, 0)
        }
        super.hideWindow()
    }
}
