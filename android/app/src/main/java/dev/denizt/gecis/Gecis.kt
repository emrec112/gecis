package dev.denizt.gecis

import android.accessibilityservice.AccessibilityService
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.LinearGradient
import android.graphics.Matrix
import android.graphics.Paint
import android.graphics.Path
import android.graphics.PixelFormat
import android.graphics.RadialGradient
import android.graphics.Shader
import android.hardware.display.DisplayManager
import android.net.LocalServerSocket
import android.net.LocalSocket
import android.os.Handler
import android.os.Looper
import android.os.Process
import android.os.SystemClock
import android.view.Gravity
import android.view.MotionEvent
import android.view.View
import android.view.WindowManager
import org.json.JSONObject
import java.util.concurrent.Executors
import kotlin.math.abs
import kotlin.math.ceil
import kotlin.math.exp
import kotlin.math.max
import kotlin.math.min
import kotlin.math.pow
import kotlin.math.sin
import kotlin.math.sqrt

/**
 * The phone's side of gecis (the Rust program in ../../, on the laptop): the phone as a screen beside the laptop's,
 * entered by pushing the pointer through the screen's edge. The laptop reaches this over
 * `adb forward … localabstract:gecis` (shell uid only) and sends the film's state; we answer with the screen size and
 * where the pointer is when it touches the facing edge.
 *
 * Two accessibility overlays, live while the laptop is connected: a 2 px strip along the facing edge that only listens
 * for the pointer hovering over it (that is how the laptop knows the pointer reached the edge, and where), and the
 * film, drawn only while it moves. Runs in [EdgeService], whose overlays need no extra permission.
 *
 * Which side of the laptop's screen the phone is on, we keep: [GecisTag] sets it when the phone touches one of the NFC
 * stickers on the lid, and the laptop hears it on connect and on every change. Our facing edge is the opposite one.
 *
 * The film mirrors the laptop's src/membrane.rs (one damped spring: depth > 0 is the funnel a push pinches, depth < 0 the
 * bulge an arrival punches in); keep the two in step. Lengths there are laptop pixels, scaled here by [k].
 */
object Gecis {
    private const val SOCKET = "gecis"
    private const val SHELL_UID = 2000

    private val main = Handler(Looper.getMainLooper())
    private var server: LocalServerSocket? = null
    private var client: Client? = null
        set(v) { field = v; changed() }

    /**
     * One laptop connection with its own writer thread. A peer that stops reading (wireless adb switched off mid-way)
     * fills the socket and blocks that writer for good; with a writer per connection the next one is unaffected, and
     * [close] shuts the socket down, which wakes the stuck write.
     */
    private class Client(val sock: LocalSocket) {
        private val out = Executors.newSingleThreadExecutor()
        fun send(line: String) = try {
            out.execute { try { sock.outputStream.write(line.toByteArray()) } catch (_: Exception) {} }
        } catch (_: Exception) {} // closed

        fun close() {
            try { sock.shutdownInput() } catch (_: Exception) {}
            try { sock.shutdownOutput() } catch (_: Exception) {}
            try { sock.close() } catch (_: Exception) {}
            out.shutdownNow()
        }
    }
    private var service: AccessibilityService? = null
    private var strip: View? = null
    private var film: Film? = null
    /** Where the phone can be, seen from the laptop's screen. */
    val SIDES = listOf("left", "right", "top", "bottom")
    private var side = "right"

    /** Called on the main thread when the connection or the side changes ([MainActivity] shows them). */
    var onChange: (() -> Unit)? = null
    val running get() = server != null
    val connected get() = client != null
    fun side(ctx: Context): String = prefs(ctx).getString("side", null) ?: side
    private fun changed() = main.post { onChange?.invoke() }
    private val facing get() = when (side) { "left" -> "right"; "right" -> "left"; "top" -> "bottom"; else -> "top" }

    private fun prefs(ctx: Context) = ctx.applicationContext.getSharedPreferences("gecis", Context.MODE_PRIVATE)

    /** The phone is now on [newSide] of the laptop's screen (an NFC sticker was touched). Main thread. */
    fun setSide(ctx: Context, newSide: String) {
        prefs(ctx).edit().putString("side", newSide).apply()
        changed()
        if (newSide == side) return
        side = newSide
        if (client != null) {
            show()
            send(JSONObject().put("t", "side").put("side", side))
        }
    }

    fun start(s: AccessibilityService) {
        if (server != null) return
        service = s
        val srv = try {
            LocalServerSocket(SOCKET)
        } catch (_: Exception) {
            return // taken: an older instance of us
        }
        server = srv
        changed()
        Thread({
            while (true) {
                val sock = try { srv.accept() } catch (_: Exception) { break }
                val uid = try { sock.peerCredentials.uid } catch (_: Exception) { -1 }
                if (uid != SHELL_UID && uid != Process.myUid()) {
                    sock.close()
                    continue
                }
                val c = Client(sock)
                main.post { client?.close(); client = c }
                Thread({ serve(c) }, "gecis-client").start()
            }
        }, "gecis").start()
    }

    fun stop() {
        try { server?.close() } catch (_: Exception) {}
        server = null
        changed()
        client?.close()
        client = null
        hide()
        service = null
    }

    private fun serve(c: Client) {
        try {
            c.sock.inputStream.bufferedReader().forEachLine { line ->
                val m = try { JSONObject(line) } catch (_: Exception) { return@forEachLine }
                main.post { handle(m) }
            }
        } catch (_: Exception) {}
        main.post {
            if (client === c) {
                client = null
                hide()
            }
        }
    }

    private fun send(m: JSONObject) {
        client?.send(m.toString() + "\n")
    }

    // ───── the push back to the laptop, measured here: no lag between what the pointer did and what counts ─────

    private const val RESIST_DP = 170f // pointer travel into the edge, past where it stops, that breaks through
    private const val HOLD_MS = 90L // pressure leaks away once the push stops for this long
    private const val LEAK_S = 0.2f
    private const val SETTLE_MS = 250L // after arming: the last of the arrival's placement moves still trickle in

    private var active = false // input is on the phone and its pointer placed: the edge counts pushes
    private var armedAt = 0L
    private var pressure = 0f
    private var pushAt = 0f // where along the edge
    private var lastPush = 0L
    private var leaking = false

    /** The pointer on our edge at [along] was asked to move [into] px into it (negative: away). */
    private fun pushed(along: Float, into: Float) {
        val now = SystemClock.uptimeMillis()
        if (!active || into == 0f || now - armedAt < SETTLE_MS) return
        val resist = RESIST_DP * (service?.resources?.displayMetrics?.density ?: 2.6f)
        if (into > 0f) {
            pressure += into / resist
            pushAt = along
            lastPush = now
        } else if (pressure > 0f) {
            pressure = max(0f, pressure + 2f * into / resist)
        } else return
        if (pressure >= 1f) {
            active = false // until the laptop gives the pointer back
            pressure = 0f
            film?.burst(along)
            send(JSONObject().put("t", "cross").put("y", along.toDouble()))
            return
        }
        showPressure()
        if (!leaking) {
            leaking = true
            main.postDelayed(::leak, 16)
        }
    }

    private fun leak() {
        if (pressure <= 0f) { leaking = false; return }
        val now = SystemClock.uptimeMillis()
        if (now - lastPush > HOLD_MS) {
            pressure *= exp(-0.016f / LEAK_S)
            if (pressure < 0.02f) pressure = 0f
            showPressure()
        }
        main.postDelayed(::leak, 16)
    }

    private fun letGo() {
        if (pressure > 0f) {
            pressure = 0f
            showPressure()
        }
    }

    /** Gives easily at first, then stiffens (as on the laptop). */
    private fun showPressure() = film?.push(pushAt, 1f - (1f - min(pressure, 1f)).pow(1.7f))

    /** Where along our edge the pointer was last reported (NaN: off it), so a still pointer isn't reported again. */
    private var lastEdge = Float.NaN

    private fun sendEdge(along: Float) {
        if (along == lastEdge || (along.isNaN() && lastEdge.isNaN())) return
        lastEdge = along
        send(JSONObject().put("t", "edge").put("y", if (along.isNaN()) JSONObject.NULL else along.toDouble()))
    }

    private fun handle(m: JSONObject) {
        when (m.optString("t")) {
            "hello" -> {
                // what we remember, else the laptop's guess
                val s = service ?: return
                lastEdge = Float.NaN // a new laptop: tell it afresh
                side = prefs(s).getString("side", null) ?: m.optString("side", "right").takeIf { it in SIDES } ?: "right"
                show()
                sendScreen()
                send(JSONObject().put("t", "side").put("side", side))
            }
            "ping" -> send(JSONObject().put("t", "pong"))
            "active" -> {
                active = m.optBoolean("on")
                armedAt = SystemClock.uptimeMillis()
                letGo()
            }
            "push" -> film?.push(m.optDouble("y").toFloat(), m.optDouble("p").toFloat())
            "burst" -> film?.burst(m.optDouble("y").toFloat())
            "arrive" -> film?.arrive(m.optDouble("y").toFloat())
            // the computer's clipboard, sent as input comes over: paste it here
            "clip" -> service?.getSystemService(ClipboardManager::class.java)
                ?.setPrimaryClip(ClipData.newPlainText("gecis", m.optString("text")))
        }
    }

    /** From the display's mode and rotation: window metrics can still be the old orientation's when it rotates. */
    private fun sendScreen() {
        val d = service?.getSystemService(DisplayManager::class.java)?.getDisplay(0) ?: return
        val (pw, ph) = d.mode.physicalWidth to d.mode.physicalHeight
        val turned = d.rotation == android.view.Surface.ROTATION_90 || d.rotation == android.view.Surface.ROTATION_270
        val (w, h) = if (turned == (pw < ph)) ph to pw else pw to ph
        send(JSONObject().put("t", "screen").put("w", w).put("h", h))
    }

    private val displays = object : DisplayManager.DisplayListener {
        override fun onDisplayAdded(id: Int) = Unit
        override fun onDisplayRemoved(id: Int) = Unit
        override fun onDisplayChanged(id: Int) { if (id == 0) sendScreen() } // rotated
    }

    /** An overlay along our facing edge, [thickness] px thick (MATCH_PARENT for the whole screen). */
    private fun overlay(thickness: Int, touchable: Boolean) = WindowManager.LayoutParams(
        if (facing == "left" || facing == "right") thickness else WindowManager.LayoutParams.MATCH_PARENT,
        if (facing == "left" || facing == "right") WindowManager.LayoutParams.MATCH_PARENT else thickness,
        WindowManager.LayoutParams.TYPE_ACCESSIBILITY_OVERLAY,
        WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE or WindowManager.LayoutParams.FLAG_LAYOUT_IN_SCREEN or
            WindowManager.LayoutParams.FLAG_LAYOUT_NO_LIMITS or
            (if (touchable) 0 else WindowManager.LayoutParams.FLAG_NOT_TOUCHABLE),
        PixelFormat.TRANSLUCENT,
    ).apply {
        gravity = when (facing) {
            "left" -> Gravity.TOP or Gravity.LEFT
            "right" -> Gravity.TOP or Gravity.RIGHT
            "top" -> Gravity.TOP or Gravity.LEFT
            else -> Gravity.BOTTOM or Gravity.LEFT
        }
        layoutInDisplayCutoutMode = WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_ALWAYS
        fitInsetsTypes = 0
        title = "gecis"
    }

    private fun show() {
        val s = service ?: return
        hide()
        val wm = s.getSystemService(WindowManager::class.java)
        val f = Film(s, facing).apply { visibility = View.GONE }
        wm.addView(f, overlay(WindowManager.LayoutParams.MATCH_PARENT, touchable = false)) // the whole screen: the shockwave crosses it
        film = f
        // the pointer can't leave the screen, so on the edge it sits over this strip; hover is all it takes
        val e = View(s)
        val sideways = facing == "left" || facing == "right"
        e.setOnHoverListener { _, ev ->
            val along = if (sideways) ev.rawY else ev.rawX
            when (ev.actionMasked) {
                MotionEvent.ACTION_HOVER_ENTER, MotionEvent.ACTION_HOVER_MOVE -> {
                    sendEdge(along)
                    // pinned to the edge, the pointer doesn't move, but the movement it was asked for still comes
                    val rel = ev.getAxisValue(if (sideways) MotionEvent.AXIS_RELATIVE_X else MotionEvent.AXIS_RELATIVE_Y)
                    pushed(along, rel * if (facing == "left" || facing == "top") -1f else 1f)
                }
                MotionEvent.ACTION_HOVER_EXIT -> {
                    sendEdge(Float.NaN)
                    letGo()
                }
            }
            true
        }
        wm.addView(e, overlay(2, touchable = true))
        strip = e
        s.getSystemService(DisplayManager::class.java).registerDisplayListener(displays, main)
    }

    private fun hide() {
        val s = service ?: return
        val wm = s.getSystemService(WindowManager::class.java)
        strip?.let { try { wm.removeView(it) } catch (_: Exception) {} }
        film?.let { try { wm.removeView(it) } catch (_: Exception) {} }
        strip = null
        film = null
        s.getSystemService(DisplayManager::class.java).unregisterDisplayListener(displays)
    }

    /** The film, drawn with paths: a fill between the edge and the rim, and the rim as a glowing line. Worked out for
     *  the left edge (x in from it, y along it) and turned onto [facing]; positions given to it are along that edge. */
    private class Film(ctx: Context, private val facing: String) : View(ctx) {
        private val k = ctx.resources.displayMetrics.density * 0.85f // laptop px → ours

        private var y = 0f
        private var depth = 0f
        private var vel = 0f
        private var target = 0f
        private var pushing = false
        private var flash = -1f // seconds since the break-through, or < 0
        private var clock = 0f
        private var last = 0L

        fun push(y: Float, p: Float) {
            if (p > 0f) this.y = y
            target = p.coerceIn(0f, 1f)
            pushing = p > 0f
            wake()
        }

        fun burst(y: Float) {
            this.y = y; target = 0f; pushing = false; vel = -10f; flash = 0f
            wake()
        }

        fun arrive(y: Float) {
            this.y = y; depth = 0f; target = 0f; pushing = false; vel = -8f; flash = 0f
            wake()
        }

        private fun wake() {
            if (visibility != VISIBLE) {
                visibility = VISIBLE
                last = SystemClock.uptimeMillis()
            }
            postInvalidateOnAnimation()
        }

        private fun idle() = !pushing && abs(depth) < 0.004f && abs(vel) < 0.03f && flash < 0f

        private fun step(dt: Float) {
            clock += dt
            val (kk, zeta) = if (pushing) 900f to 1f else 170f to 0.2f
            val w = sqrt(kk)
            val n = max(1, ceil(dt / 0.002f).toInt())
            val h = dt / n
            repeat(n) {
                vel += (-kk * (depth - target) - 2f * zeta * w * vel) * h
                depth += vel * h
            }
            if (flash >= 0f) { flash += dt; if (flash > FLASH_S) flash = -1f }
        }

        private fun spread() = (if (depth >= 0f) 46f + 120f * depth else 34f + 70f * -depth) * k

        private fun offset(dy: Float): Float {
            val u = dy / spread()
            val u2 = u * u
            var off = if (depth >= 0f) 78f * k * depth * u2 * exp(1f - u2) else 96f * k * -depth * exp(-1.3f * u2)
            if (pushing && target > 0.7f) {
                off += sin(clock * 70f + u * 4f) * 1.6f * k * (target - 0.7f) / 0.3f * exp(-u2 / 3f)
            }
            return max(0f, off)
        }

        private val fill = Paint(Paint.ANTI_ALIAS_FLAG).apply { style = Paint.Style.FILL }
        private val line = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            style = Paint.Style.STROKE; strokeCap = Paint.Cap.ROUND; strokeJoin = Paint.Join.ROUND
        }
        private val ring = Paint(Paint.ANTI_ALIAS_FLAG).apply { style = Paint.Style.STROKE }
        private val core = Paint(Paint.ANTI_ALIAS_FLAG)
        private val rim = Path()
        private val film = Path()

        override fun onDraw(canvas: Canvas) {
            val now = SystemClock.uptimeMillis()
            step(min(0.05f, (now - last) / 1000f))
            last = now
            if (idle()) {
                visibility = GONE
                return
            }
            when (facing) { // drawn for the left edge
                "right" -> canvas.scale(-1f, 1f, width / 2f, 0f)
                "top" -> canvas.concat(Matrix().apply { setValues(floatArrayOf(0f, 1f, 0f, 1f, 0f, 0f, 0f, 0f, 1f)) })
                "bottom" -> canvas.concat(Matrix().apply { setValues(floatArrayOf(0f, 1f, 0f, -1f, 0f, height.toFloat(), 0f, 0f, 1f)) })
            }
            val amount = min(1f, abs(depth) * 5f)
            if (amount > 0.004f) {
                val s = spread()
                val reach = s * 4f
                rim.rewind()
                film.rewind()
                film.moveTo(0f, y - reach)
                var yy = y - reach
                var first = true
                while (yy <= y + reach) {
                    val x = offset(yy - y)
                    if (first) rim.moveTo(x, yy) else rim.lineTo(x, yy)
                    film.lineTo(x, yy)
                    first = false
                    yy += 2f
                }
                film.lineTo(0f, y + reach)
                film.close()
                // yellow where it's pushed, green along the arms, fading out along the edge
                val a = (amount * 255).toInt()
                fun c(rgb: Int, alpha: Float) = Color.argb((a * alpha).toInt().coerceIn(0, 255), Color.red(rgb), Color.green(rgb), Color.blue(rgb))
                val stops = floatArrayOf(0f, 0.28f, 0.5f, 0.72f, 1f)
                fill.shader = LinearGradient(0f, y - reach, 0f, y + reach,
                    intArrayOf(c(GREEN, 0f), c(GREEN, 0.18f), c(YELLOW, 0.26f), c(GREEN, 0.18f), c(GREEN, 0f)), stops, Shader.TileMode.CLAMP)
                canvas.drawPath(film, fill)
                val heat = if (depth > 0f) min(depth, 1f).pow(3) else 0f
                val tip = mixRgb(YELLOW, Color.WHITE, heat)
                for ((width, alpha) in GLOW) {
                    line.strokeWidth = width * k
                    line.shader = LinearGradient(0f, y - reach, 0f, y + reach,
                        intArrayOf(c(GREEN, 0f), c(GREEN, alpha * 0.8f), c(tip, alpha), c(GREEN, alpha * 0.8f), c(GREEN, 0f)), stops, Shader.TileMode.CLAMP)
                    canvas.drawPath(rim, line)
                }
            }
            if (flash >= 0f) {
                val t = flash / FLASH_S
                val fade = (1f - t).pow(2)
                val r = (30f + 900f * t) * k
                for ((width, alpha) in GLOW) {
                    ring.strokeWidth = width * k
                    ring.color = Color.argb((255 * alpha * fade).toInt(), 0xfb, 0xf0, 0xb0)
                    canvas.drawCircle(0f, y, r, ring)
                }
                core.shader = RadialGradient(0f, y, 80f * k, Color.argb((180 * fade).toInt(), 255, 255, 255), Color.TRANSPARENT, Shader.TileMode.CLAMP)
                canvas.drawCircle(0f, y, 80f * k, core)
            }
            postInvalidateOnAnimation()
        }

        companion object {
            const val FLASH_S = 0.55f
            val YELLOW = Color.rgb(0xf7, 0xe1, 0x60)
            val GREEN = Color.rgb(0x16, 0xfa, 0x66)
            /** stroke width (laptop px) and opacity, widest first: a halo around a bright core */
            val GLOW = listOf(18f to 0.08f, 9f to 0.16f, 4f to 0.4f, 1.6f to 0.95f)

            fun mixRgb(a: Int, b: Int, t: Float) = Color.rgb(
                (Color.red(a) + (Color.red(b) - Color.red(a)) * t).toInt(),
                (Color.green(a) + (Color.green(b) - Color.green(a)) * t).toInt(),
                (Color.blue(a) + (Color.blue(b) - Color.blue(a)) * t).toInt(),
            )
        }
    }
}
