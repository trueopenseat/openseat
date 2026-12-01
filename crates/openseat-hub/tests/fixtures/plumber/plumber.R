#* The fixture's answer.
#* @serializer unboxedJSON
#* @get /
function() {
  list(fixture = "plumber", answer = 6 * 7,
       profile = getOption("openseat.fixture.profile", "not run"))
}

#* Adds two numbers given in the query.
#* @serializer unboxedJSON
#* @get /sum
function(a, b) {
  list(sum = as.numeric(a) + as.numeric(b))
}
