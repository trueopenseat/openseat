library(shiny)
ui <- fluidPage(sliderInput("n", "N", 1, 10, 5), textOutput("txt"))
server <- function(input, output, session) output$txt <- renderText(input$n * 2)
shinyApp(ui, server)
