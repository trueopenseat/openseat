from shiny import App, ui, render
app_ui = ui.page_fluid(ui.input_slider("n", "N", 1, 10, 5), ui.output_text("txt"))
def server(input, output, session):
    @render.text
    def txt():
        return f"n*2 = {input.n() * 2}"
app = App(app_ui, server)
