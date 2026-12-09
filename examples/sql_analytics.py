import marimo

__generated_with = "marimo-rs 0.1.0"
app = marimo.App(app_title="Reactive SQL Analytics (marimo-rs)")


@app.cell
def _():
    import marimo as mo
    return (mo,)


@app.cell
def _(mo):
    min_hours = mo.ui.slider(0, 50, step=5, value=10, label="Minimum study hours")
    return (min_hours,)


@app.cell
def _(min_hours, mo):
    mo.sql("CREATE TABLE IF NOT EXISTS fields (name TEXT, hours REAL, projects INT)")
    mo.sql("DELETE FROM fields")
    mo.sql("INSERT INTO fields VALUES ('Optics & Quanta', 48.5, 5), ('Verified AI & Proof', 72.0, 9), ('Biophysics', 24.0, 3), ('Local Silicon', 39.5, 6), ('Brains & EEG', 61.0, 4)")
    mo.sql(f"SELECT name, hours, projects FROM fields WHERE hours >= {float(min_hours.value)} ORDER BY hours DESC")
    return


if __name__ == "__main__":
    app.run()
