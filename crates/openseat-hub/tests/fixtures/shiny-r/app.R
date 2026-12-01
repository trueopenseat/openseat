library(shiny)

ui <- fluidPage(
  numericInput("n", "A number", 6),
  textOutput("answer")
)

server <- function(input, output, session) {
  output$answer <- renderText({
    # The bundle's .Rprofile sets this option. The Hub starts R so that the
    # file is not read; the test sees which happened.
    profile <- getOption("openseat.fixture.profile", "not run")
    paste0("computed:", input$n * 7, " profile:", profile)
  })
}

shinyApp(ui, server)
