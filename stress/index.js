
const fs = require( "fs" )

const projectrtp = require( "../index.js" ).projectrtp
const utils = require( "./utils.js" )

const scenarios = [
  "mix3",
  "dtls",
  "echorecord",
  "playbackrecord",
  "echodualrecordpower",
  "echodualrecordpausestop",
  "mix2",
  "mixunmix",
  "playbackthenmix",
  "playbackrecordtoofast"
].map( ( name ) => ( { name, "run": require( `./${name}.scenario.js` ) } ) )

/*
The purpose of this script is to load up projectrtp to expose any issues with timing.
I am not worrying about checking the accuracy of calls etc - this is what our test
folder is for.

It runs for STRESS_SECONDS (default 12 hours). Each scenario runs for a random
time that never passes the end of the run. At the end, or on SIGINT or SIGTERM,
it closes every channel, prints each scenario's scores and exits. A second
signal exits at once, with the scores so far.

  STRESS_SECONDS=120 npm run stress
  STRESS_SECONDS=120 node stress/index.js node   # channels opened through a node

We have a problem with "we should never get here - we have no more buffer available on port"
*/

const maxnumberofsessions = 1000
const secondsruntime = parseseconds( process.env.STRESS_SECONDS, 3600*12 )
const minmscalllength = 50
const maxmscalllength = 1000 * 60 * 10 /* 1000 mS per second 60 seconds per minute , n minutes */

/* once the time is up, how long running scenarios get to finish */
const msdraintime = 5000
/* once every channel is closed, how long their close events get to arrive */
const msclosetime = 3000

const startedat = Date.now()
const rununtil = startedat + secondsruntime * 1000

/**
 * @param { string | undefined } value
 * @param { number } fallback
 * @returns { number }
 */
function parseseconds( value, fallback ) {
  if( undefined === value || "" === value ) return fallback
  const n = Number( value )
  if( !Number.isFinite( n ) || 0 >= n ) {
    console.error( `STRESS_SECONDS must be a number of seconds above 0, not ${ JSON.stringify( value ) }` )
    process.exit( 2 )
  }
  return n
}

/** @type { string | undefined } why the run is stopping */
let stopping

/** wakes the main loop from its wait between scenarios */
let wake = () => {}

/**
 * @param { number } ms - the longest to wait
 * @param { () => boolean } done
 */
async function waituntil( ms, done ) {
  const until = Date.now() + ms
  while( !done() && Date.now() < until ) await utils.wait( 50 )
}

function printsummary() {
  utils.log( `Ran for ${ ( ( Date.now() - startedat ) / 1000 ).toFixed( 0 ) } s of ${ secondsruntime } s, stopped by ${ stopping }; ` +
    `${ utils.totalchannelcount() } channels closed, ${ utils.currentchannelcount() } still open` )
  console.log( utils.summary() )
}

/* Node gives SIGINT and SIGTERM no default action when it is PID 1 (in a
   container without an init), so they are handled here */
for( const signal of [ "SIGINT", "SIGTERM" ] ) {
  process.on( signal, () => {
    if( stopping && "time" !== stopping ) {
      utils.log( `${ signal } again - exiting now` )
      printsummary()
      process.exit( 130 )
    }
    stopping = signal
    utils.log( `${ signal } - closing every channel` )
    wake()
  } )
}

projectrtp.run()

const run = async () => {

  /* generate some useful files */
  await fs.promises.unlink( "/tmp/ukringing.wav" ).catch( ()=>{} )
  await fs.promises.unlink( "/tmp/powerdetectprofile.wav" ).catch( ()=>{} )
  projectrtp.tone.generate( "400+450*0.5/0/400+450*0.5/0:400/200/400/2000", "/tmp/ukringing.wav" )
  projectrtp.tone.generate( "0/800*0.5:700/2000", "/tmp/powerdetectprofile.wav" )

  if ( "node" === process.argv.slice(2)[0] ) {
    console.log( "Mode: node as listener" )
    projectrtp.server.addnode( { host: "127.0.0.1", port: 9002 } )
    await projectrtp.node.listen( "127.0.0.1", 9002 )
  } else console.log( "Mode: server as listener" )

  utils.log( `Running for ${ secondsruntime } s (STRESS_SECONDS)` )

  let currentstatsquery = 0
  const intervaletimers = [
    setInterval( () => {
      currentstatsquery++
      const prtpstats = projectrtp.stats()
      currentstatsquery--
    }, 100 ),
    setInterval( () => {
      if( currentstatsquery > 3 ) utils.log( "Problem with stats not completing" )
    }, 100 )
  ]

  while ( !stopping && rununtil > Date.now() ) {
    if( utils.currentchannelcount() < maxnumberofsessions ) {
      const scenario = scenarios[ utils.between( 0, scenarios.length ) ]
      const msleft = rununtil - Date.now()
      const mstimeout = utils.between( minmscalllength, Math.max( minmscalllength + 1, Math.min( maxmscalllength, msleft ) ) )
      const thisrun = utils.newrun( scenario.name, mstimeout )
      scenario.run( mstimeout, thisrun ).catch( ( e ) => {
        /* once stopping, a scenario still setting up finds its channels closed */
        if( stopping ) return
        utils.runfailed( thisrun )
        utils.log( `Scenario ${ scenario.name } failed: ${ e && e.stack || e }` )
      } )
    }

    await new Promise( ( resolve ) => {
      wake = resolve
      setTimeout( resolve, utils.between( 0, 1000 ) )
    } )
  }

  if( !stopping ) {
    stopping = "time"
    utils.log( "Time is up - waiting for running scenarios to finish" )
    await waituntil( msdraintime, () => 0 >= utils.currentchannelcount() || "time" !== stopping )
  }

  /* closes every channel still open; their close events score them */
  await projectrtp.shutdown()
  await waituntil( msclosetime, () => 0 >= utils.currentchannelcount() )

  clearInterval( intervaletimers[ 0 ] )
  clearInterval( intervaletimers[ 1 ] )

  printsummary()
  process.exit( 0 < utils.failedcount() ? 1 : 0 )
}

run()
