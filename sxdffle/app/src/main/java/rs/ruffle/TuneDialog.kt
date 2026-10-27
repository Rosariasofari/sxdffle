package rs.ruffle

import android.app.ActivityManager
import android.content.Context
import android.graphics.Typeface
import android.os.Handler
import android.os.Looper
import android.os.Process
import android.text.InputType
import android.util.TypedValue
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.WindowManager
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.SeekBar
import android.widget.TextView
import android.widget.Toast
import androidx.appcompat.app.AlertDialog

/**
 * SXDffle 0.261160：底层调试窗口。
 *
 * 内存回收链上的二十多个阈值（摘库 idle 四档、逐出触发水位、兜底失效轮数、
 * mimalloc 归还水位、GC 债务、保留头部长度……）原本全是原生侧的硬编码常量，
 * 调一个数就要重编译、重装机、再打一场战报，一轮二十分钟。
 *
 * 这里把它们摊成可拖的滑块，写完**下一轮采样（约 15 秒）就生效**，不用重启。
 * 做多因子扫描时先固定其它项、只动一个，看「运行中 RSS」这条曲线的斜率变化。
 *
 * 数值本身存在原生侧的原子变量里，进程级全局 —— 关掉窗口不会丢，杀进程才恢复默认。
 */
object TuneDialog {

    private data class Def(
        val id: String,
        val group: String,
        val label: String,
        val unit: String,
        val min: Int,
        val max: Int,
        val step: Int,
        val value: Int,
        val desc: String,
    )

    private fun dp(ctx: Context, v: Int): Int =
        TypedValue.applyDimension(TypedValue.COMPLEX_UNIT_DIP, v.toFloat(), ctx.resources.displayMetrics)
            .toInt()

    private fun fmt(v: Int, unit: String): String =
        if (unit.isEmpty()) v.toString() else "$v$unit"

    /** 当前进程 PSS（MB），比 Java 堆的 totalMemory 更接近「运行中 RSS」那一行。 */
    private fun pssMb(ctx: Context): Int = runCatching {
        val am = ctx.getSystemService(Context.ACTIVITY_SERVICE) as ActivityManager
        val infos = am.getProcessMemoryInfo(intArrayOf(Process.myPid()))
        infos[0].totalPss / 1024
    }.getOrDefault(0)

    fun show(ctx: Context) {
        // 没进过游戏时 `EmbedFlashController` 的 object 可能还没初始化，
        // 直接调 native 会抛 UnsatisfiedLinkError。这里先自己 load 一次
        // （重复 load 是安全的），保证只点菜单、没开播也能调参。
        runCatching { System.loadLibrary("sxdffle") }
        val raw = runCatching { EmbedFlashController.nativeTuneList() }.getOrNull()
        if (raw.isNullOrBlank()) {
            Toast.makeText(ctx, "原生库加载失败，读不到参数表", Toast.LENGTH_SHORT).show()
            return
        }

        val defs = raw.lineSequence()
            .filter { it.isNotBlank() }
            .mapNotNull { line ->
                val f = line.split("\t", limit = 9)
                if (f.size < 9) return@mapNotNull null
                Def(
                    id = f[0],
                    group = f[1],
                    label = f[2],
                    unit = f[7],
                    min = f[4].toIntOrNull() ?: return@mapNotNull null,
                    max = f[5].toIntOrNull() ?: return@mapNotNull null,
                    step = (f[6].toIntOrNull() ?: 1).coerceAtLeast(1),
                    value = f[3].toIntOrNull() ?: 0,
                    desc = f[8].replace('\u0001', '\n'),
                )
            }
            .toList()

        if (defs.isEmpty()) {
            Toast.makeText(ctx, "参数表为空", Toast.LENGTH_SHORT).show()
            return
        }

        val root = LinearLayout(ctx).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(ctx, 18), dp(ctx, 6), dp(ctx, 18), dp(ctx, 6))
        }

        val head = TextView(ctx).apply {
            textSize = 12f
            setTextColor(0xFF8899A6.toInt())
            text = "改完约 15 秒生效 · 点数值可精确输入"
        }
        root.addView(head)

        val rssView = TextView(ctx).apply {
            textSize = 13f
            setTextColor(0xFF4FA3FF.toInt())
            setPadding(0, dp(ctx, 4), 0, dp(ctx, 6))
        }
        root.addView(rssView)

        val body = LinearLayout(ctx).apply { orientation = LinearLayout.VERTICAL }
        val refreshers = ArrayList<() -> Unit>()

        var lastGroup = ""
        for (d in defs) {
            if (d.group != lastGroup) {
                lastGroup = d.group
                body.addView(TextView(ctx).apply {
                    text = d.group
                    textSize = 13f
                    setTypeface(typeface, Typeface.BOLD)
                    setTextColor(0xFFE8EDF2.toInt())
                    setPadding(0, dp(ctx, 12), 0, dp(ctx, 2))
                })
            }

            // 当前值：说明弹窗、输入弹窗、滑块三方共用，提到最前面。
            var current = d.value

            val row = LinearLayout(ctx).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
            }
            val name = TextView(ctx).apply {
                text = d.label
                textSize = 13f
                setTextColor(0xFFD5DDE5.toInt())
                layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
            }
            val valText = TextView(ctx).apply {
                text = fmt(d.value, d.unit)
                textSize = 14f
                setTypeface(Typeface.MONOSPACE, Typeface.BOLD)
                setTextColor(0xFF4FA3FF.toInt())
                setPadding(dp(ctx, 8), dp(ctx, 2), dp(ctx, 2), dp(ctx, 2))
            }
            row.addView(name)
            row.addView(valText)
            body.addView(row)

            // SXDffle 0.261161：点名字看详细说明（默认值、联动关系、调大调小的后果）。
            name.setOnClickListener {
                AlertDialog.Builder(ctx)
                    .setTitle(d.label)
                    .setMessage(
                        d.desc + "\n\n—— 标识：" + d.id +
                            "\n—— 范围：" + d.min + " ~ " + d.max + d.unit +
                            "（步进 " + d.step + "）" +
                            "\n—— 默认：" + d.value + d.unit +
                            "\n—— 当前：" + current + d.unit
                    )
                    .setPositiveButton("知道了", null)
                    .show()
            }

            val steps = ((d.max - d.min) / d.step).coerceAtLeast(1)
            val bar = SeekBar(ctx).apply {
                max = steps
                progress = ((d.value - d.min) / d.step).coerceIn(0, steps)
                setPadding(0, 0, 0, 0)
            }
            body.addView(bar, LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, dp(ctx, 34)
            ))

            val apply = { v: Int ->
                val nv = runCatching { EmbedFlashController.nativeTuneSet(d.id, v) }.getOrDefault(-1)
                if (nv >= 0) {
                    current = nv
                    valText.text = fmt(nv, d.unit)
                    val p = ((nv - d.min) / d.step).coerceIn(0, steps)
                    if (bar.progress != p) bar.progress = p
                }
                nv
            }

            bar.setOnSeekBarChangeListener(object : SeekBar.OnSeekBarChangeListener {
                override fun onProgressChanged(sb: SeekBar?, progress: Int, fromUser: Boolean) {
                    if (fromUser) apply(d.min + progress * d.step)
                }

                override fun onStartTrackingTouch(sb: SeekBar?) {}
                override fun onStopTrackingTouch(sb: SeekBar?) {}
            })

            valText.setOnClickListener {
                val et = EditText(ctx).apply {
                    inputType = InputType.TYPE_CLASS_NUMBER or InputType.TYPE_NUMBER_FLAG_SIGNED
                    setText(current.toString())
                    setSelection(text.length)
                    hint = "${d.min} ~ ${d.max}"
                }
                AlertDialog.Builder(ctx)
                    .setTitle("${d.label}（${d.min}~${d.max}${d.unit}）")
                    .setView(et)
                    .setPositiveButton("确定") { _, _ ->
                        val v = et.text.toString().trim().toIntOrNull()
                        if (v != null) apply(v) else
                            Toast.makeText(ctx, "请输入整数", Toast.LENGTH_SHORT).show()
                    }
                    .setNeutralButton("默认 ${d.value}") { _, _ -> apply(d.value) }
                    .setNegativeButton("取消", null)
                    .show()
            }

            refreshers.add {
                // 每轮从原生侧回读，避免别处改过（例如「全部默认」）时显示不同步。
                val v = runCatching {
                    val list = EmbedFlashController.nativeTuneList()
                    list.lineSequence().firstOrNull { it.startsWith(d.id + "\t") }
                        ?.split("\t", limit = 8)?.getOrNull(3)?.toIntOrNull()
                }.getOrNull() ?: current
                current = v
                valText.text = fmt(v, d.unit)
                val p = ((v - d.min) / d.step).coerceIn(0, steps)
                if (bar.progress != p) bar.progress = p
            }
        }

        val scroll = ScrollView(ctx).apply { addView(body) }
        root.addView(scroll, LinearLayout.LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f
        ))

        val dialog = AlertDialog.Builder(ctx)
            .setTitle("底层调试 · 参数")
            .setView(root)
            .setPositiveButton("关闭", null)
            .setNeutralButton("全部默认") { _, _ ->
                runCatching { EmbedFlashController.nativeTuneResetAll() }
                refreshers.forEach { it() }
                Toast.makeText(ctx, "已恢复默认值", Toast.LENGTH_SHORT).show()
            }
            .create()

        dialog.setOnShowListener {
            dialog.window?.setLayout(
                WindowManager.LayoutParams.MATCH_PARENT,
                (ctx.resources.displayMetrics.heightPixels * 0.82f).toInt()
            )
        }
        dialog.show()

        // RSS 实时读数：调参时唯一需要盯的反馈量。
        val handler = Handler(Looper.getMainLooper())
        val tick = object : Runnable {
            override fun run() {
                if (!dialog.isShowing) return
                val mb = pssMb(ctx)
                rssView.text = "当前 PSS：${mb}MB" +
                    (if (mb > 0 && mb < 2000) "  ← 已进 2G 内" else "")
                handler.postDelayed(this, 1000)
            }
        }
        handler.post(tick)
        dialog.setOnDismissListener { handler.removeCallbacks(tick) }
    }
}
