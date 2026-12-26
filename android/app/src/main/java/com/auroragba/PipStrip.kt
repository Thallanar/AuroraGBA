package com.auroragba

import android.app.Activity
import android.util.TypedValue
import android.view.Gravity
import android.widget.LinearLayout

/**
 * Faixa da janela flutuante da caça (picture-in-picture), embaixo da imagem do
 * jogo: alvo e tentativas enquanto caça; azul ao achar o shiny; laranja se a caça
 * parou por falta de preparo. Quem decide o tamanho da janela é o Android, então
 * texto e ícone acompanham a altura da faixa.
 */
class PipStrip(act: Activity, private val host: Host) : LinearLayout(act) {
    private val ui = Ui(act)
    private val dot = android.view.View(act)
    private val icon = ui.icon(R.drawable.ic_sparkle)
    private val label = ui.text("", bold = true).apply {
        isSingleLine = true
        ellipsize = android.text.TextUtils.TruncateAt.END
        includeFontPadding = false
    }
    private val count = ui.text("", bold = true).apply {
        isSingleLine = true
        includeFontPadding = false
        fontFeatureSettings = "tnum"
    }

    init {
        orientation = HORIZONTAL
        gravity = Gravity.CENTER_VERTICAL
        addView(dot)
        addView(icon)
        addView(label, LayoutParams(0, LayoutParams.WRAP_CONTENT, 1f))
        addView(count, LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.WRAP_CONTENT))
    }

    fun showHunting(target: String, attempts: String) = paint(Pal.BG, Pal.TEXT, null, target, attempts)

    /** Achou: "Shiny!" ou, na caça por espécie, o [name] do Pokémon. */
    fun showFound(name: String?, attempts: String) =
        paint(Pal.ACCENT, Pal.ON_ACCENT, R.drawable.ic_sparkle, name ?: host.tr(R.string.pip_shiny), attempts)

    fun showStopped() = paint(WARN, ON_WARN, R.drawable.ic_warning, host.tr(R.string.pip_stopped), "")

    private fun paint(bg: Int, fg: Int, iconRes: Int?, text: String, attempts: String) {
        setBackgroundColor(bg)
        dot.visibility = if (iconRes == null) VISIBLE else GONE
        icon.visibility = if (iconRes == null) GONE else VISIBLE
        if (iconRes != null) {
            icon.setImageResource(iconRes)
            icon.imageTintList = android.content.res.ColorStateList.valueOf(fg)
        }
        label.text = text
        label.setTextColor(fg)
        count.text = attempts
        count.setTextColor(fg)
    }

    override fun onSizeChanged(w: Int, h: Int, oldw: Int, oldh: Int) {
        super.onSizeChanged(w, h, oldw, oldh)
        if (h == 0) return
        // `post`: mexer no layout dos filhos dentro do próprio layout se perde.
        post {
            val gap = h / 5
            setPadding(h * 2 / 5, 0, h * 2 / 5, 0)
            label.setTextSize(TypedValue.COMPLEX_UNIT_PX, h * 0.46f)
            count.setTextSize(TypedValue.COMPLEX_UNIT_PX, h * 0.46f)
            val d = h * 2 / 7
            dot.background = ui.oval(Pal.ACCENT)
            dot.layoutParams = LayoutParams(d, d).apply { marginEnd = gap }
            icon.layoutParams = LayoutParams(h / 2, h / 2).apply { marginEnd = gap }
        }
    }

    private companion object {
        const val WARN = 0xFFF0B46A.toInt()
        const val ON_WARN = 0xFF2A1A05.toInt()
    }
}
