import marimo

__generated_with = "marimo-rs 0.1.0"
app = marimo.App(app_title="Embedding Explorer (marimo-rs)")


@app.cell
def _():
    import marimo as mo
    import math
    return (math, mo)


@app.cell(hide_code=True)
def _(mo):
    mo.md("""
    # Reactive 2D Embedding Explorer

    Drag anywhere on the scatter plot to **brush-select** a semantic region, or click a cluster in the legend to isolate it. The reactive data table below updates immediately.
    """)
    return


@app.cell
def _(math):
    _names = [
        "Optics & Quanta",
        "Brains & Epistemics",
        "Verified AI & Proof",
        "Sensors & Hardware",
        "Biophysics",
        "Local Silicon & Linux",
    ]
    _centers = [(-1.3, 0.9), (0.0, 1.3), (1.3, 0.8), (-1.2, -1.0), (0.2, -1.1), (1.4, -0.7)]
    points = []
    for _c, _name in enumerate(_names):
        _cx, _cy = _centers[_c]
        for _i in range(45):
            _a = _i * 2.39996
            _r = 0.08 * math.sqrt(_i + 1)
            points.append({
                "id": f"pt-{_c}-{_i}",
                "label": f"{_name} concept {_i + 1}",
                "x": round(_cx + math.cos(_a) * _r, 3),
                "y": round(_cy + math.sin(_a) * _r * 0.82, 3),
                "cluster": _c,
                "cluster_name": _name,
                "year": 2018 + (_i % 9),
                "weight": round(1.0 + (_i % 5) * 0.7, 1),
                "summary": f"Cluster member in {_name}",
            })
    return (points,)


@app.cell(hide_code=True)
def _(mo, points):
    mo.ui.embedding_scatter(points, title="Semantic Knowledge Embedding")
    return


if __name__ == "__main__":
    app.run()
