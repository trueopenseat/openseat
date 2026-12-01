from shiny import App, render, ui

app_ui = ui.page_fluid(
    ui.input_numeric("n", "A number", 6),
    ui.output_text("answer"),
)


def server(input, output, session):
    @render.text
    def answer():
        return f"computed:{input.n() * 7}"


app = App(app_ui, server)
