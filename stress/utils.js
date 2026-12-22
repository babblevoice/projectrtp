

module.exports.log = function( message ) {
  const d = new Date()
  const datestring = (
    "0" + d.getDate()).slice(-2) + "-" + ("0"+(d.getMonth()+1)).slice(-2) + "-" +
    d.getFullYear() + " " + ("0" + d.getHours()).slice(-2) + ":" + ( "0" + d.getMinutes() ).slice( -2 ) + ":" + ( "0" + d.getSeconds() ).slice( -2 )

  console.log( "[" + datestring + "] " + message )
}

let channelcount = 0
let totalcount = 0
module.exports.lognewchannel = () => {
  channelcount++
  module.exports.log( `New channel opened - current count now ${channelcount}` )
}

/**
 * Channels open for less than this many packets are not scored: their
 * score says more about set-up time than about lost packets.
 */
const minscoredpackets = 10

/**
 * Per scenario: { runs, failed, channels, scored, received, expected, low, reasons }
 * @type { Map< string, object > }
 */
const results = new Map()

/**
 * @param { string } name
 * @returns { object }
 */
function resultsfor( name ) {
  if( !results.has( name ) ) {
    results.set( name, { "runs": 0, "failed": 0, "channels": 0, "scored": 0, "received": 0, "expected": 0, "low": 0, "reasons": {} } )
  }
  return results.get( name )
}

/**
 * Start one run of a scenario. Each channel it closes is scored against the
 * time it ran, up to mstimeout: a run cut short by the end of the test is
 * scored on the part it ran.
 * @param { string } name - the scenario's name, for the summary
 * @param { number } mstimeout - how long the scenario means to run
 * @returns { { name: string, mstimeout: number, startedat: number } }
 */
module.exports.newrun = ( name, mstimeout ) => {
  resultsfor( name ).runs++
  return { name, mstimeout, "startedat": Date.now() }
}

/**
 * A run that threw (an expect that failed, say).
 * @param { { name: string } } run
 */
module.exports.runfailed = ( run ) => {
  resultsfor( run.name ).failed++
}

/**
 * Log a channel's close and score it: the packets it received over the
 * packets a 20 mS stream would have sent it in the time it ran.
 * @param { string } message
 * @param { object } d - the close event
 * @param { { name: string, mstimeout: number, startedat: number } } run - from newrun
 */
module.exports.logclosechannel = ( message, d, run ) => {
  channelcount--
  totalcount++
  module.exports.log( message )

  const ranms = Math.min( run.mstimeout, Date.now() - run.startedat )
  const expected = Math.round( ranms / 20 )
  const received = d.stats.in[ "count" ]
  const score = 0 < expected ? received / expected : 0

  const r = resultsfor( run.name )
  r.channels++
  r.reasons[ d.reason ] = ( r.reasons[ d.reason ] || 0 ) + 1
  if( minscoredpackets <= expected ) {
    r.scored++
    r.received += received
    r.expected += expected
    if( 0.25 >= score ) r.low++
  }

  let scoremsg = ` Score: ${ score.toFixed( 2 ) }`

  // Colour based on score: red, yellow, green
  if( 0.25 >= score ) scoremsg = "\x1B[31m" + scoremsg
  else if( 0.7 >= score ) scoremsg = "\x1B[33m" + scoremsg
  else scoremsg = "\x1B[32m" + scoremsg
  scoremsg += "\x1B[37m"

  module.exports.log( `Expected number of packets: ${ expected }, Received: ${ received },` + scoremsg )
  module.exports.log( `Channel closed - current count now ${ channelcount } total channels this session ${ totalcount }` )
}

/**
 * The scores per scenario, as a table: score is the packets received over
 * the packets expected, summed over the scored channels; low counts the
 * scored channels at 0.25 or under.
 * @returns { string }
 */
module.exports.summary = () => {
  const head = [ "scenario", "runs", "failed", "channels", "scored", "received", "expected", "score", "low", "close reasons" ]
  const rows = [ head ]
  const all = { "runs": 0, "failed": 0, "channels": 0, "scored": 0, "received": 0, "expected": 0, "low": 0 }
  for( const [ name, r ] of [ ...results ].sort( ( a, b ) => a[ 0 ].localeCompare( b[ 0 ] ) ) ) {
    for( const k in all ) all[ k ] += r[ k ]
    const reasons = Object.entries( r.reasons ).map( ( [ k, v ] ) => `${k} ${v}` ).join( ", " )
    rows.push( [ name, r.runs, r.failed, r.channels, r.scored, r.received, r.expected,
      0 < r.expected ? ( r.received / r.expected ).toFixed( 2 ) : "-", r.low, reasons ] )
  }
  rows.push( [ "all", all.runs, all.failed, all.channels, all.scored, all.received, all.expected,
    0 < all.expected ? ( all.received / all.expected ).toFixed( 2 ) : "-", all.low, "" ] )

  const widths = head.map( ( _, i ) => Math.max( ...rows.map( ( row ) => String( row[ i ] ).length ) ) )
  return rows.map( ( row ) => row.map( ( c, i ) =>
    ( 0 === i || i === row.length - 1 ) ? String( c ).padEnd( widths[ i ] ) : String( c ).padStart( widths[ i ] )
  ).join( "  " ).trimEnd() ).join( "\n" ) +
    `\n(channels open for under ${ minscoredpackets * 20 } mS are not scored)`
}

/**
 * @returns { number } runs that threw, over all scenarios
 */
module.exports.failedcount = () => {
  let n = 0
  for( const r of results.values() ) n += r.failed
  return n
}

module.exports.totalchannelcount = () => {
  return totalcount
}

module.exports.currentchannelcount = () => {
  return channelcount
}

module.exports.mktemp = () => {
  return "project_" + (Math.random() + 1).toString(36).substring(7)
}

module.exports.mktempwav = () => {
  return "/tmp/project_" + (Math.random() + 1).toString(36).substring(7) + ".wav"
}

/**
 * 
 * @param { number } min - lower value 
 * @param { number } max - upper value
 * @returns { number }
 */
module.exports.between = ( min, max ) => {
  return Math.floor(
    Math.random() * ( max - min ) + min
  )
}

/**
 * 
 * @param { number } min - min time mS
 * @param { number } max - max time mS
 * @returns { Promise }
 */
module.exports.waitbetween = async ( min, max ) => {
  await new Promise( ( resolve ) => { setTimeout( () => resolve(), module.exports.between( min, max ) ) } )
}

/**
 * 
 * @param { number } ms 
 */
module.exports.wait = async ( ms ) => {
  await new Promise( ( resolve ) => { setTimeout( () => resolve(), ms ) } )
}

const possiblecodecs = [ 0, 8, 9, 97 ]
/**
 * Returns random supported CODEC
 * @returns { number }
 */
module.exports.randcodec = () => {
  return possiblecodecs[ module.exports.between( 0, possiblecodecs.length ) ]
}
